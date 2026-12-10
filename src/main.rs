use std::collections::{BTreeMap, HashMap};
use std::env;
use std::error::Error;
use std::fs;
use std::io;
use std::panic;
use std::path::{Path, PathBuf};
use std::process::{self, Command, ExitStatus};

use codetracer_ctfs::CtfsReader;
use codetracer_trace_types::{
    EventLogKind, FieldTypeRecord, FunctionId, Line, TypeId, TypeKind, TypeSpecificInfo,
    ValueRecord,
};
use codetracer_trace_writer::meta_dat::{read_meta_dat_flags, FLAG_HAS_SPAN_STREAM};
use codetracer_trace_writer_nim::{
    read_span_stream_json, NimTraceReaderHandle, NimTraceWriter, SpanRecord,
    TraceEventsFileFormat as NimFormat, SPAN_STATUS_ERROR, SPAN_STATUS_OK, SPAN_STATUS_UNKNOWN,
};
use serde::{Deserialize, Serialize};

const BINARY_NAME: &str = "codetracer-beam-recorder";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const FIXTURE_PROGRAM: &str = "codetracer_elixir_m2_bridge";
const FIXTURE_SOURCE: &str = "test-programs/elixir/canonical_flow/lib/canonical_flow.ex";
const RUNTIME_APP_NAME: &str = "codetracer_erlang_runtime";
const RUNTIME_THREAD_ID: u64 = 1;

fn main() {
    match run() {
        Ok(code) => process::exit(code),
        Err(diagnostic) => {
            eprintln!("{}", diagnostic.to_json_line());
            process::exit(1);
        }
    }
}

fn run() -> Result<i32, RecorderDiagnostic> {
    let mut args = env::args().skip(1).collect::<Vec<_>>();

    if args.is_empty() {
        print_help();
        return Ok(0);
    }

    match args.remove(0).as_str() {
        "-h" | "--help" => print_help(),
        "-V" | "--version" | "version" => print_version(),
        "record" => return record_command("record", args),
        "instrument" => return build_command("instrument", args),
        "compile" => return build_command("compile", args),
        "writer-fixture" => write_fixture(args)
            .map(|_| ())
            .map_err(|error| RecorderDiagnostic::writer_initialization_failed(error.to_string()))?,
        "read-bundle-summary" => read_bundle_summary_command(args)
            .map_err(|error| RecorderDiagnostic::writer_initialization_failed(error.to_string()))?,
        "read-spans" => read_spans_command(args)
            .map_err(|error| RecorderDiagnostic::writer_initialization_failed(error.to_string()))?,
        command => {
            return Err(RecorderDiagnostic::invalid_arguments(format!(
                "unknown command: {command}"
            )))
        }
    }

    Ok(0)
}

fn print_help() {
    println!(
        "{BINARY_NAME} - CodeTracer BEAM Recorder (Erlang and Elixir)

Usage:
  {BINARY_NAME} record [OPTIONS] [--] COMMAND [ARGS...]
  {BINARY_NAME} instrument [OPTIONS] --source-dir PATH
  {BINARY_NAME} compile [OPTIONS] --source-dir PATH
  {BINARY_NAME} read-spans --bundle DIR [--all]
  {BINARY_NAME} version

The recorder writes trace bundles in CTFS format exclusively. Use
`ct print` from codetracer-trace-format to convert a recorded bundle
into JSON or other human-readable forms.

Options:
  -o, --out-dir PATH    Output directory for trace artifacts [default: ./ct-traces/]
      --build-dir PATH  Directory for instrumented BEAMs and recorder metadata
      --source-dir PATH Erlang/generated Erlang source directory (repeatable)
      --source-map PATH Sparse source map JSON file or directory (repeatable)
      --include-module PATTERN Include module name pattern (repeatable)
      --exclude-module PATTERN Exclude module name pattern (repeatable)
      --root-mfa MFA    Root entrypoint as module:function/arity
      --capture-messages BOOL Capture BEAM send/receive messages [default: true]
      --value-max-depth N
      --value-max-sequence-items N
      --value-max-binary-bytes N
      --value-max-map-pairs N
      --value-max-string-bytes N
      --tracer-backend BACKEND   Tracer backend: process (default, reference) or native (M16)
      --tracer-queue-limit N     Native-backend queue size cap (default: 65536)
      --tracer-overflow-policy P Native-backend overflow policy: block (default) or drop
  -h, --help            Show this help text
  -V, --version         Show recorder version

Environment:
  CODETRACER_BEAM_RECORDER_OUT_DIR    Output directory overridden by --out-dir
                                      (legacy alias: CODETRACER_ELIXIR_RECORDER_OUT_DIR)
  CODETRACER_BEAM_RECORDER_DISABLED   Set to 1 or true to run target without recording
                                      (legacy alias: CODETRACER_ELIXIR_RECORDER_DISABLED)
  CODETRACER_BEAM_RECORDER_TRACER_BACKEND   process|native (overridden by --tracer-backend)
  CODETRACER_BEAM_RECORDER_QUEUE_LIMIT      Native-backend queue size cap
  CODETRACER_BEAM_RECORDER_OVERFLOW_POLICY  block|drop (default block)"
    );
}

fn print_version() {
    println!("{BINARY_NAME} {VERSION}");
}

fn record_command(subcommand: &'static str, args: Vec<String>) -> Result<i32, RecorderDiagnostic> {
    match parse_record_options(args)? {
        ParsedRecordCommand::Help => {
            print_help();
            Ok(0)
        }
        ParsedRecordCommand::Version => {
            print_version();
            Ok(0)
        }
        ParsedRecordCommand::Record(options) => {
            if recording_disabled() {
                return run_target(&options.target).map(exit_code);
            }

            ensure_output_directory(&options.out_dir)?;
            let mut session = RecordingSession::begin(subcommand, &options)?;
            let outcome = run_prepared_target(&session.prepared_target)?;
            let code = exit_code(outcome.status);
            session
                .finish(code, &outcome.output)
                .map_err(|error| match error.code {
                    "writer_finalization_failed" => RecorderDiagnostic::trace_write_failed(
                        error.detail.unwrap_or(error.message),
                    ),
                    _ => error,
                })?;
            Ok(code)
        }
    }
}

fn build_command(subcommand: &'static str, args: Vec<String>) -> Result<i32, RecorderDiagnostic> {
    match parse_build_options(args.clone()) {
        Ok(BuildParseResult::Help) => {
            print_help();
            Ok(0)
        }
        Ok(BuildParseResult::Version) => {
            print_version();
            Ok(0)
        }
        Ok(BuildParseResult::Build(options)) => {
            let build = prepare_standalone_build(&options)?;
            write_standalone_build_summary(&options.build_dir, subcommand, &build)
                .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;
            println!(
                "{}",
                serde_json::json!({
                    "status": "ok",
                    "subcommand": subcommand,
                    "build_dir": options.build_dir,
                    "instrumented_ebin": build.instrumented_ebin,
                    "manifest_count": build.manifests.len(),
                    "trace_function_count": build.trace_functions.len()
                })
            );
            Ok(0)
        }
        Err(error) if should_fall_back_to_legacy_alias(&args, &error) => {
            record_command(subcommand, args)
        }
        Err(error) => Err(error),
    }
}

fn recording_disabled() -> bool {
    let value = match env::var("CODETRACER_BEAM_RECORDER_DISABLED") {
        Ok(value) => Some(value),
        Err(_) => match env::var("CODETRACER_ELIXIR_RECORDER_DISABLED") {
            Ok(value) => {
                eprintln!(
                    "[codetracer-beam-recorder] note: CODETRACER_ELIXIR_RECORDER_DISABLED \
                     is deprecated; please use CODETRACER_BEAM_RECORDER_DISABLED."
                );
                Some(value)
            }
            Err(_) => None,
        },
    };
    value
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Reads the recorder output directory env var, preferring the BEAM-prefixed
/// name and emitting a one-line stderr deprecation note when only the legacy
/// Elixir-prefixed name is set.
fn out_dir_env() -> Option<PathBuf> {
    if let Some(value) = env::var_os("CODETRACER_BEAM_RECORDER_OUT_DIR") {
        return Some(PathBuf::from(value));
    }
    if let Some(value) = env::var_os("CODETRACER_ELIXIR_RECORDER_OUT_DIR") {
        eprintln!(
            "[codetracer-beam-recorder] note: CODETRACER_ELIXIR_RECORDER_OUT_DIR \
             is deprecated; please use CODETRACER_BEAM_RECORDER_OUT_DIR."
        );
        return Some(PathBuf::from(value));
    }
    None
}

fn default_standalone_build_dir() -> PathBuf {
    PathBuf::from("_codetracer")
        .join("beam-recorder")
        .join("standalone")
}

fn should_fall_back_to_legacy_alias(args: &[String], error: &RecorderDiagnostic) -> bool {
    error.code == "invalid_arguments"
        && args.iter().any(|arg| arg == "--")
        && !args.iter().any(|arg| {
            arg == "--source-dir"
                || arg.starts_with("--source-dir=")
                || arg == "--build-dir"
                || arg.starts_with("--build-dir=")
        })
}

fn parse_bool_flag(value: &str) -> Result<bool, RecorderDiagnostic> {
    match value {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(RecorderDiagnostic::invalid_arguments(format!(
            "expected boolean true/false, got {value}"
        ))),
    }
}

fn parse_u32_option(name: &str, value: Option<&String>) -> Result<u32, RecorderDiagnostic> {
    let Some(value) = value else {
        return Err(RecorderDiagnostic::invalid_arguments(format!(
            "{name} requires a non-negative integer"
        )));
    };
    value.parse::<u32>().map_err(|_| {
        RecorderDiagnostic::invalid_arguments(format!(
            "{name} requires a non-negative integer, got {value}"
        ))
    })
}

fn parse_root_mfa(value: &str) -> Result<RootMfa, RecorderDiagnostic> {
    let Some((module, rest)) = value.split_once(':') else {
        return Err(RecorderDiagnostic::invalid_arguments(format!(
            "invalid root MFA {value}; expected module:function/arity"
        )));
    };
    let Some((function, arity)) = rest.rsplit_once('/') else {
        return Err(RecorderDiagnostic::invalid_arguments(format!(
            "invalid root MFA {value}; expected module:function/arity"
        )));
    };
    let arity = arity.parse::<u32>().map_err(|_| {
        RecorderDiagnostic::invalid_arguments(format!(
            "invalid root MFA arity in {value}; expected module:function/arity"
        ))
    })?;
    Ok(RootMfa {
        module: module.to_string(),
        function: function.to_string(),
        arity,
    })
}

fn value_limit_env(value_limits: &ValueLimitOptions) -> Vec<(String, String)> {
    let mut envs = Vec::new();
    if let Some(value) = value_limits.max_depth {
        envs.push((
            "CODETRACER_ELIXIR_VALUE_MAX_DEPTH".to_string(),
            value.to_string(),
        ));
    }
    if let Some(value) = value_limits.max_sequence_items {
        envs.push((
            "CODETRACER_ELIXIR_VALUE_MAX_SEQUENCE_ITEMS".to_string(),
            value.to_string(),
        ));
    }
    if let Some(value) = value_limits.max_binary_bytes {
        envs.push((
            "CODETRACER_ELIXIR_VALUE_MAX_BINARY_BYTES".to_string(),
            value.to_string(),
        ));
    }
    if let Some(value) = value_limits.max_map_pairs {
        envs.push((
            "CODETRACER_ELIXIR_VALUE_MAX_MAP_PAIRS".to_string(),
            value.to_string(),
        ));
    }
    if let Some(value) = value_limits.max_string_bytes {
        envs.push((
            "CODETRACER_ELIXIR_VALUE_MAX_STRING_BYTES".to_string(),
            value.to_string(),
        ));
    }
    envs
}

/// Resolve a bare target command name (`mix`, `erl`, `rebar3`, …) to a
/// concrete executable path, honoring Windows executable extensions.
///
/// The OS process launcher behind `Command::new` only appends `.exe` on
/// Windows — it will not find `mix.bat` / `mix.cmd` (the form the Elixir
/// and rebar3 installers ship). Searching `PATHEXT` ourselves lets the
/// BEAM target launch uniformly on Windows and Unix. The real Windows
/// executable extensions are tried before the bare name so a launcher
/// directory that ships both a Unix shell script and a `.bat` resolves
/// to the `.bat`. Returns `None` when nothing matches, in which case the
/// caller falls back to the bare name (and any inherited launcher logic).
fn resolve_target_command(program: &str) -> Option<PathBuf> {
    // An explicit path is used verbatim.
    if program.contains('/') || program.contains('\\') {
        let p = PathBuf::from(program);
        return p.is_file().then_some(p);
    }

    #[cfg(windows)]
    let exts: Vec<String> = {
        let raw = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        raw.split(';')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .chain(std::iter::once(String::new()))
            .collect()
    };
    #[cfg(not(windows))]
    let exts: Vec<String> = vec![String::new()];

    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        for ext in &exts {
            let candidate = dir.join(format!("{program}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Returns `true` for a Windows batch launcher (`.bat` / `.cmd`).
#[allow(dead_code)]
fn is_windows_batch(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("bat") | Some("cmd")
    )
}

/// Quote one token for `cmd.exe`'s command-line parser.
///
/// `cmd /c` re-tokenizes its tail itself, so each token must be wrapped
/// so embedded spaces, parentheses, `&`, `|`, `^`, etc. (all present in
/// the BEAM `-e <elixir expr>` payload) are treated literally. Wrapping
/// in double quotes makes `cmd` keep the token whole; inside quotes only
/// `"` and `%` need care — `"` is doubled and `%` cannot appear in our
/// generated expressions, so a plain quote-wrap is sufficient here.
#[cfg(windows)]
fn cmd_quote(token: &str) -> String {
    format!("\"{}\"", token.replace('"', "\"\""))
}

#[cfg(windows)]
fn batch_command(batch: &Path, args: &[String], envs: &[(String, String)]) -> Command {
    use std::os::windows::process::CommandExt;

    // `cmd /c "<line>"`: cmd strips the single outer pair of quotes and
    // executes the remainder verbatim. Build that remainder ourselves
    // with `raw_arg` so Rust's own argument quoting (and its >=1.77
    // batch-file argument validator) does not interfere.
    let mut line = String::from("/c \"");
    line.push_str(&cmd_quote(&batch.display().to_string()));
    for arg in args {
        line.push(' ');
        line.push_str(&cmd_quote(arg));
    }
    line.push('"');

    let mut command = Command::new("cmd");
    command
        .raw_arg(&line)
        .envs(envs.iter().map(|(k, v)| (k, v)));
    command
}

/// What the recorded program wrote while it ran.
///
/// The recorder forwards both streams to its own, byte for byte, so a
/// recorded run still looks and behaves exactly like an unrecorded one —
/// and keeps a copy, which `RecordingSession::finish` writes into the trace
/// as `EventLogKind::Write` (stdout) and `EventLogKind::WriteStderr` (stderr)
/// events. Without this the trace would describe
/// the program's control flow but none of its OUTPUT, and "did this run
/// really produce that line?" would be unanswerable from the trace alone.
///
/// These bytes are the raw stream. The copy that reaches the TRACE is
/// normalised by [`RecordingSession::write_recorded_output`] — one event per
/// line, lossy UTF-8 — because the trace's event model is text lines. Only
/// the forwarding to the terminal is byte-exact; see
/// docs/known-limitations.md.
#[derive(Debug, Default)]
struct RecordedOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Debug)]
struct TargetOutcome {
    status: ExitStatus,
    output: RecordedOutput,
}

fn run_target(target: &[String]) -> Result<ExitStatus, RecorderDiagnostic> {
    let prepared = PreparedTarget::plain(target.to_vec());
    run_prepared_target(&prepared).map(|outcome| outcome.status)
}

fn run_prepared_target(target: &PreparedTarget) -> Result<TargetOutcome, RecorderDiagnostic> {
    // Resolve `.bat`/`.cmd` launchers (`mix`, `rebar3`, …) the OS process
    // launcher would otherwise miss on Windows.
    let resolved = resolve_target_command(&target.command);

    #[cfg(windows)]
    if let Some(path) = resolved.as_deref() {
        if is_windows_batch(path) {
            // Rust >= 1.77 refuses to launch a `.bat`/`.cmd` directly when
            // an argument contains characters its CVE-2024-24576 validator
            // deems unsafe (the BEAM `-e <elixir expr>` payload trips
            // this). Route batch launchers through `cmd /c` with a
            // hand-built, cmd-quoted command line so the expression
            // survives cmd's re-tokenization intact.
            let command = batch_command(path, &target.args, &target.env);
            return spawn_and_tee(command)
                .map_err(|error| RecorderDiagnostic::target_spawn_failed(&target.command, error));
        }
    }

    let program: &std::ffi::OsStr = resolved
        .as_deref()
        .map(|p| p.as_os_str())
        .unwrap_or_else(|| target.command.as_ref());
    let mut command = Command::new(program);
    command
        .args(&target.args)
        .envs(target.env.iter().map(|(key, value)| (key, value)));
    spawn_and_tee(command)
        .map_err(|error| RecorderDiagnostic::target_spawn_failed(&target.command, error))
}

/// Run `command` with its output piped, copying every byte through to the
/// recorder's own stdout/stderr as it arrives while keeping a copy.
///
/// Streaming rather than `Command::output()` matters: a recorded program may
/// be long-running or interactive-ish (`rebar3 shell`, a web server), and its
/// output must appear when it happens, not at exit. Both streams are drained
/// concurrently so neither pipe can fill up and deadlock the child.
fn spawn_and_tee(mut command: Command) -> io::Result<TargetOutcome> {
    use std::io::{Read, Write};
    use std::process::Stdio;

    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;

    fn drain<R: Read + Send + 'static, W: Write + Send + 'static>(
        mut reader: R,
        mut writer: W,
    ) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut collected = Vec::new();
            let mut buffer = [0_u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        collected.extend_from_slice(&buffer[..count]);
                        let _ = writer.write_all(&buffer[..count]);
                        let _ = writer.flush();
                    }
                }
            }
            collected
        })
    }

    let stdout_handle = child
        .stdout
        .take()
        .map(|stream| drain(stream, io::stdout()));
    let stderr_handle = child
        .stderr
        .take()
        .map(|stream| drain(stream, io::stderr()));

    let status = child.wait()?;
    let stdout = stdout_handle
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    let stderr = stderr_handle
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();

    Ok(TargetOutcome {
        status,
        output: RecordedOutput { stdout, stderr },
    })
}

fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

#[derive(Debug)]
enum ParsedRecordCommand {
    Help,
    Version,
    Record(Box<RecordOptions>),
}

enum BuildParseResult {
    Help,
    Version,
    Build(BuildOptions),
}

#[derive(Clone, Debug)]
struct RecordOptions {
    out_dir: PathBuf,
    target: Vec<String>,
    build_dir: Option<PathBuf>,
    source_dirs: Vec<PathBuf>,
    source_maps: Vec<PathBuf>,
    include_modules: Vec<String>,
    exclude_modules: Vec<String>,
    root_mfa: Option<RootMfa>,
    capture_messages: bool,
    value_limits: ValueLimitOptions,
    /// M16: tracer-backend selection. `process` (default) uses the
    /// reference gen_server tracer in `codetracer_session.erl`. `native`
    /// dispatches to `codetracer_native_tracer.erl` which spawns a
    /// dedicated writer process with atomic sequence numbers, an
    /// explicit overflow policy, and a shutdown barrier.
    tracer_backend: TracerBackend,
    /// M16: queue limit for the native backend. Tests that need to force
    /// overflow set this to a small value.
    tracer_queue_limit: Option<u64>,
    /// M16: overflow policy for the native backend (`block` blocks the
    /// producer, `drop` increments a counter and emits a
    /// `recorder_overflow` diagnostic line).
    tracer_overflow_policy: Option<OverflowPolicy>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TracerBackend {
    Process,
    Native,
}

impl TracerBackend {
    fn as_str(self) -> &'static str {
        match self {
            TracerBackend::Process => "process",
            TracerBackend::Native => "native",
        }
    }

    fn parse(value: &str) -> Result<Self, RecorderDiagnostic> {
        match value {
            "process" => Ok(TracerBackend::Process),
            "native" => Ok(TracerBackend::Native),
            other => Err(RecorderDiagnostic::invalid_arguments(format!(
                "--tracer-backend expects process|native, got {other}"
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OverflowPolicy {
    Block,
    Drop,
}

impl OverflowPolicy {
    fn as_str(self) -> &'static str {
        match self {
            OverflowPolicy::Block => "block",
            OverflowPolicy::Drop => "drop",
        }
    }

    fn parse(value: &str) -> Result<Self, RecorderDiagnostic> {
        match value {
            "block" => Ok(OverflowPolicy::Block),
            "drop" => Ok(OverflowPolicy::Drop),
            other => Err(RecorderDiagnostic::invalid_arguments(format!(
                "--tracer-overflow-policy expects block|drop, got {other}"
            ))),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ValueLimitOptions {
    max_depth: Option<u32>,
    max_sequence_items: Option<u32>,
    max_binary_bytes: Option<u32>,
    max_map_pairs: Option<u32>,
    max_string_bytes: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RootMfa {
    module: String,
    function: String,
    arity: u32,
}

#[derive(Clone, Debug)]
struct BuildOptions {
    build_dir: PathBuf,
    source_dirs: Vec<PathBuf>,
    source_maps: Vec<PathBuf>,
    include_modules: Vec<String>,
    exclude_modules: Vec<String>,
    /// The launcher the build is being prepared for, when known
    /// (`record --source-dir … -- <command> …`). It selects the BEAM
    /// toolchain the runtime app and the instrumented modules are compiled
    /// with — see [`runtime_compiler_for_target`]. `None` for the standalone
    /// `compile` / `instrument` subcommands, which infer it from the
    /// discovered sources instead.
    target_command: Option<String>,
}

#[derive(Clone, Debug)]
struct PreparedTarget {
    command: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    injection_decision: String,
    /// BEAM module that hosts the recording entry point (e.g.
    /// `canonical_flow` for `-s canonical_flow main`). Used to anchor the
    /// trace's `start()` location on the entry module's *source file*
    /// rather than on whichever discovered path happens to sort first —
    /// the latter wrongly picks build manifests like `Makefile`,
    /// `rebar.config`, or `mix.exs` over the real `.erl`/`.ex` source.
    /// `None` for non-BEAM targets and Mix `-e` expressions where no
    /// single entry module is identifiable.
    entry_module: Option<String>,
}

impl PreparedTarget {
    fn plain(target: Vec<String>) -> Self {
        let mut iter = target.into_iter();
        let command = iter.next().unwrap_or_default();
        Self {
            command,
            args: iter.collect(),
            env: Vec::new(),
            injection_decision: "runtime not injected for non-BEAM target".to_string(),
            entry_module: None,
        }
    }
}

fn parse_record_options(args: Vec<String>) -> Result<ParsedRecordCommand, RecorderDiagnostic> {
    let mut out_dir = out_dir_env();
    let mut build_dir = None;
    let mut source_dirs = Vec::new();
    let mut source_maps = Vec::new();
    let mut include_modules = Vec::new();
    let mut exclude_modules = Vec::new();
    let mut root_mfa = None;
    let mut capture_messages = true;
    let mut value_limits = ValueLimitOptions::default();
    let mut tracer_backend = tracer_backend_env()?;
    let mut tracer_queue_limit = tracer_queue_limit_env()?;
    let mut tracer_overflow_policy = tracer_overflow_policy_env()?;
    let mut target = Vec::new();
    let mut index = 0;

    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--" => {
                target = args[index + 1..].to_vec();
                break;
            }
            "-h" | "--help" => return Ok(ParsedRecordCommand::Help),
            "-V" | "--version" => return Ok(ParsedRecordCommand::Version),
            "-o" | "--out-dir" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a path"
                    )));
                };
                out_dir = Some(PathBuf::from(value));
            }
            "--build-dir" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a path"
                    )));
                };
                build_dir = Some(PathBuf::from(value));
            }
            "--source-dir" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a path"
                    )));
                };
                source_dirs.push(PathBuf::from(value));
            }
            "--source-map" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a path"
                    )));
                };
                source_maps.push(PathBuf::from(value));
            }
            "--include-module" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a pattern"
                    )));
                };
                include_modules.push(value.clone());
            }
            "--exclude-module" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a pattern"
                    )));
                };
                exclude_modules.push(value.clone());
            }
            "--root-mfa" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires module:function/arity"
                    )));
                };
                root_mfa = Some(parse_root_mfa(value)?);
            }
            "--capture-messages" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires true or false"
                    )));
                };
                capture_messages = parse_bool_flag(value)?;
            }
            "--value-max-depth" => {
                index += 1;
                value_limits.max_depth = Some(parse_u32_option(arg, args.get(index))?);
            }
            "--value-max-sequence-items" => {
                index += 1;
                value_limits.max_sequence_items = Some(parse_u32_option(arg, args.get(index))?);
            }
            "--value-max-binary-bytes" => {
                index += 1;
                value_limits.max_binary_bytes = Some(parse_u32_option(arg, args.get(index))?);
            }
            "--value-max-map-pairs" => {
                index += 1;
                value_limits.max_map_pairs = Some(parse_u32_option(arg, args.get(index))?);
            }
            "--value-max-string-bytes" => {
                index += 1;
                value_limits.max_string_bytes = Some(parse_u32_option(arg, args.get(index))?);
            }
            "--tracer-backend" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires process|native"
                    )));
                };
                tracer_backend = TracerBackend::parse(value)?;
            }
            "--tracer-queue-limit" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a positive integer"
                    )));
                };
                let parsed = value.parse::<u64>().map_err(|_| {
                    RecorderDiagnostic::invalid_arguments(format!(
                        "--tracer-queue-limit requires a positive integer, got {value}"
                    ))
                })?;
                if parsed == 0 {
                    return Err(RecorderDiagnostic::invalid_arguments(
                        "--tracer-queue-limit must be > 0",
                    ));
                }
                tracer_queue_limit = Some(parsed);
            }
            "--tracer-overflow-policy" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires block|drop"
                    )));
                };
                tracer_overflow_policy = Some(OverflowPolicy::parse(value)?);
            }
            _ if arg.starts_with("--tracer-backend=") => {
                tracer_backend = TracerBackend::parse(arg.trim_start_matches("--tracer-backend="))?;
            }
            _ if arg.starts_with("--tracer-queue-limit=") => {
                let value = arg.trim_start_matches("--tracer-queue-limit=");
                let parsed = value.parse::<u64>().map_err(|_| {
                    RecorderDiagnostic::invalid_arguments(format!(
                        "--tracer-queue-limit requires a positive integer, got {value}"
                    ))
                })?;
                if parsed == 0 {
                    return Err(RecorderDiagnostic::invalid_arguments(
                        "--tracer-queue-limit must be > 0",
                    ));
                }
                tracer_queue_limit = Some(parsed);
            }
            _ if arg.starts_with("--tracer-overflow-policy=") => {
                tracer_overflow_policy = Some(OverflowPolicy::parse(
                    arg.trim_start_matches("--tracer-overflow-policy="),
                )?);
            }
            _ if arg.starts_with("--out-dir=") => {
                out_dir = Some(PathBuf::from(arg.trim_start_matches("--out-dir=")));
            }
            _ if arg.starts_with("--build-dir=") => {
                build_dir = Some(PathBuf::from(arg.trim_start_matches("--build-dir=")));
            }
            _ if arg.starts_with("--source-dir=") => {
                source_dirs.push(PathBuf::from(arg.trim_start_matches("--source-dir=")));
            }
            _ if arg.starts_with("--source-map=") => {
                source_maps.push(PathBuf::from(arg.trim_start_matches("--source-map=")));
            }
            _ if arg.starts_with("--include-module=") => {
                include_modules.push(arg.trim_start_matches("--include-module=").to_string());
            }
            _ if arg.starts_with("--exclude-module=") => {
                exclude_modules.push(arg.trim_start_matches("--exclude-module=").to_string());
            }
            _ if arg.starts_with("--root-mfa=") => {
                root_mfa = Some(parse_root_mfa(arg.trim_start_matches("--root-mfa="))?);
            }
            _ if arg.starts_with("--capture-messages=") => {
                capture_messages = parse_bool_flag(arg.trim_start_matches("--capture-messages="))?;
            }
            _ if arg.starts_with('-') => {
                return Err(RecorderDiagnostic::invalid_arguments(format!(
                    "unknown recorder option before target separator: {arg}"
                )));
            }
            _ => {
                target = args[index..].to_vec();
                break;
            }
        }
        index += 1;
    }

    if target.is_empty() {
        return Err(RecorderDiagnostic::missing_target());
    }

    Ok(ParsedRecordCommand::Record(Box::new(RecordOptions {
        out_dir: out_dir.unwrap_or_else(|| PathBuf::from("./ct-traces")),
        target,
        build_dir,
        source_dirs,
        source_maps,
        include_modules,
        exclude_modules,
        root_mfa,
        capture_messages,
        value_limits,
        tracer_backend,
        tracer_queue_limit,
        tracer_overflow_policy,
    })))
}

fn tracer_backend_env() -> Result<TracerBackend, RecorderDiagnostic> {
    match env::var("CODETRACER_BEAM_RECORDER_TRACER_BACKEND") {
        Ok(value) => TracerBackend::parse(&value),
        Err(_) => Ok(TracerBackend::Process),
    }
}

fn tracer_queue_limit_env() -> Result<Option<u64>, RecorderDiagnostic> {
    match env::var("CODETRACER_BEAM_RECORDER_QUEUE_LIMIT") {
        Ok(value) => value
            .parse::<u64>()
            .map(Some)
            .map_err(|_| {
                RecorderDiagnostic::invalid_arguments(format!(
                    "CODETRACER_BEAM_RECORDER_QUEUE_LIMIT requires a positive integer, got {value}"
                ))
            })
            .and_then(|opt| match opt {
                Some(0) => Err(RecorderDiagnostic::invalid_arguments(
                    "CODETRACER_BEAM_RECORDER_QUEUE_LIMIT must be > 0",
                )),
                other => Ok(other),
            }),
        Err(_) => Ok(None),
    }
}

fn tracer_overflow_policy_env() -> Result<Option<OverflowPolicy>, RecorderDiagnostic> {
    match env::var("CODETRACER_BEAM_RECORDER_OVERFLOW_POLICY") {
        Ok(value) => OverflowPolicy::parse(&value).map(Some),
        Err(_) => Ok(None),
    }
}

fn parse_build_options(args: Vec<String>) -> Result<BuildParseResult, RecorderDiagnostic> {
    let mut build_dir = None;
    let mut source_dirs = Vec::new();
    let mut source_maps = Vec::new();
    let mut include_modules = Vec::new();
    let mut exclude_modules = Vec::new();
    let mut index = 0;

    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-h" | "--help" => return Ok(BuildParseResult::Help),
            "-V" | "--version" => return Ok(BuildParseResult::Version),
            "--build-dir" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a path"
                    )));
                };
                build_dir = Some(PathBuf::from(value));
            }
            "--source-dir" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a path"
                    )));
                };
                source_dirs.push(PathBuf::from(value));
            }
            "--source-map" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a path"
                    )));
                };
                source_maps.push(PathBuf::from(value));
            }
            "--include-module" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a pattern"
                    )));
                };
                include_modules.push(value.clone());
            }
            "--exclude-module" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(RecorderDiagnostic::invalid_arguments(format!(
                        "{arg} requires a pattern"
                    )));
                };
                exclude_modules.push(value.clone());
            }
            _ if arg.starts_with("--build-dir=") => {
                build_dir = Some(PathBuf::from(arg.trim_start_matches("--build-dir=")));
            }
            _ if arg.starts_with("--source-dir=") => {
                source_dirs.push(PathBuf::from(arg.trim_start_matches("--source-dir=")));
            }
            _ if arg.starts_with("--source-map=") => {
                source_maps.push(PathBuf::from(arg.trim_start_matches("--source-map=")));
            }
            _ if arg.starts_with("--include-module=") => {
                include_modules.push(arg.trim_start_matches("--include-module=").to_string());
            }
            _ if arg.starts_with("--exclude-module=") => {
                exclude_modules.push(arg.trim_start_matches("--exclude-module=").to_string());
            }
            "--" => {
                return Err(RecorderDiagnostic::invalid_arguments(
                    "standalone instrument/compile do not execute target commands",
                ));
            }
            _ if arg.starts_with('-') => {
                return Err(RecorderDiagnostic::invalid_arguments(format!(
                    "unknown build option: {arg}"
                )));
            }
            _ => source_dirs.push(PathBuf::from(arg)),
        }
        index += 1;
    }

    if source_dirs.is_empty() {
        return Err(RecorderDiagnostic::invalid_arguments(
            "compile/instrument requires --source-dir PATH",
        ));
    }

    Ok(BuildParseResult::Build(BuildOptions {
        build_dir: build_dir.unwrap_or_else(default_standalone_build_dir),
        source_dirs,
        source_maps,
        include_modules,
        exclude_modules,
        target_command: None,
    }))
}

fn ensure_output_directory(path: &Path) -> Result<(), RecorderDiagnostic> {
    if path.exists() && !path.is_dir() {
        return Err(RecorderDiagnostic::invalid_output_dir(
            path,
            "path exists but is not a directory",
        ));
    }

    fs::create_dir_all(path)
        .map_err(|error| RecorderDiagnostic::invalid_output_dir(path, error.to_string()))
}

#[derive(Debug, Serialize)]
struct RecorderDiagnostic {
    #[serde(rename = "type")]
    diagnostic_type: &'static str,
    code: &'static str,
    message: String,
    detail: Option<String>,
}

impl RecorderDiagnostic {
    fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::new("invalid_arguments", message.into(), None)
    }

    fn invalid_output_dir(path: &Path, detail: impl Into<String>) -> Self {
        Self::new(
            "invalid_output_dir",
            format!("invalid output directory: {}", path.display()),
            Some(detail.into()),
        )
    }

    fn missing_target() -> Self {
        Self::new(
            "missing_target",
            "record requires a target command".to_string(),
            Some(
                "pass target arguments after recorder options, optionally separated by --"
                    .to_string(),
            ),
        )
    }

    fn writer_initialization_failed(detail: impl Into<String>) -> Self {
        Self::new(
            "writer_initialization_failed",
            "failed to initialize trace writer".to_string(),
            Some(detail.into()),
        )
    }

    fn runtime_bootstrap_failed(detail: impl Into<String>) -> Self {
        Self::new(
            "runtime_bootstrap_failed",
            "failed to prepare BEAM runtime session".to_string(),
            Some(detail.into()),
        )
    }

    fn writer_finalization_failed(detail: impl Into<String>) -> Self {
        Self::new(
            "writer_finalization_failed",
            "failed to finalize trace writer".to_string(),
            Some(detail.into()),
        )
    }

    fn compile_failed(detail: impl Into<String>) -> Self {
        Self::new(
            "compile_failure",
            "failed to compile instrumented Erlang build".to_string(),
            Some(detail.into()),
        )
    }

    fn source_map_failed(detail: impl Into<String>) -> Self {
        Self::new(
            "source_map_failure",
            "failed to load source map".to_string(),
            Some(detail.into()),
        )
    }

    fn module_filter_mismatch(detail: impl Into<String>) -> Self {
        Self::new(
            "module_filter_mismatch",
            "module filters matched no Erlang modules".to_string(),
            Some(detail.into()),
        )
    }

    fn trace_write_failed(detail: impl Into<String>) -> Self {
        Self::new(
            "trace_write_failure",
            "failed to write trace artifacts".to_string(),
            Some(detail.into()),
        )
    }

    fn target_spawn_failed(command: &str, error: io::Error) -> Self {
        Self::new(
            "target_spawn_failed",
            format!("failed to execute target command: {command}"),
            Some(error.to_string()),
        )
    }

    fn new(code: &'static str, message: String, detail: Option<String>) -> Self {
        Self {
            diagnostic_type: "recorder_error",
            code,
            message,
            detail,
        }
    }

    fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            r#"{"type":"recorder_error","code":"diagnostic_serialization_failed"}"#.to_string()
        })
    }
}

struct RecordingSession {
    writer: NimTraceWriter,
    out_dir: PathBuf,
    program_name: String,
    subcommand: &'static str,
    options: RecordOptions,
    runtime: RuntimeSession,
    prepared_target: PreparedTarget,
}

impl RecordingSession {
    fn begin(
        subcommand: &'static str,
        options: &RecordOptions,
    ) -> Result<Self, RecorderDiagnostic> {
        let program_name = target_program_name(&options.target[0]);
        // Recorded program argv (everything after the launcher command) is
        // forwarded into the CTFS `meta.dat` metadata via the Nim writer.
        let program_args: Vec<String> = options.target.iter().skip(1).cloned().collect();
        let runtime = RuntimeSession::prepare(options)?;
        let prepared_target = runtime.prepare_target(options)?;
        let writer = panic::catch_unwind({
            let program_name = program_name.clone();
            let program_args = program_args.clone();
            move || NimTraceWriter::new(&program_name, &program_args, NimFormat::Ctfs)
        })
        .map_err(|payload| {
            RecorderDiagnostic::writer_initialization_failed(panic_payload(payload))
        })?;

        let mut session = Self {
            writer,
            out_dir: options.out_dir.clone(),
            program_name,
            subcommand,
            options: options.clone(),
            runtime,
            prepared_target,
        };
        session.initialize_writer()?;
        Ok(session)
    }

    /// Pick the source file the trace's `start()` location should anchor
    /// on.
    ///
    /// The writer's `start()` location becomes step #0 of the trace —
    /// it is what the GUI shows after `run-to-entry` before the runtime's
    /// own trace events advance the cursor. It must therefore name the
    /// program's *entry source file* (`canonical_flow.erl` /
    /// `canonical_flow.ex`), never a build manifest.
    ///
    /// `RuntimeSession::source_paths` is the sorted+deduped output of
    /// `discover_source_paths`, which appends build manifests
    /// (`Makefile`, `rebar.config`, `mix.exs`) after the real sources and
    /// then sorts the whole list. Sorting interleaves them, so a bare
    /// `.first()` frequently returns `…/canonical_flow/Makefile` — the
    /// historical cause of the GUI landing on `Makefile:1`.
    ///
    /// Selection order:
    ///   1. The source file whose stem matches the recorded entry module
    ///      (`PreparedTarget::entry_module`), if known.
    ///   2. Otherwise, the first discovered path that is *not* a build
    ///      manifest.
    ///   3. Otherwise (only build manifests, or nothing discovered),
    ///      `None` so the caller falls back to the recording anchor.
    fn select_start_anchor(&self) -> Option<PathBuf> {
        let paths = &self.runtime.source_paths;

        if let Some(entry_module) = self.prepared_target.entry_module.as_deref() {
            if let Some(matching) = paths.iter().find(|path| {
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(|stem| stem.eq_ignore_ascii_case(entry_module))
                    .unwrap_or(false)
            }) {
                return Some(matching.clone());
            }
        }

        paths
            .iter()
            .find(|path| !is_build_manifest(path))
            .or_else(|| paths.first())
            .cloned()
    }

    fn initialize_writer(&mut self) -> Result<(), RecorderDiagnostic> {
        let current_dir = env::current_dir().map_err(|error| {
            RecorderDiagnostic::writer_initialization_failed(format!(
                "failed to read current directory: {error}"
            ))
        })?;
        let events_path = self.out_dir.join("trace.json");
        let source_path = self
            .select_start_anchor()
            .unwrap_or_else(|| recording_anchor_path(&self.options.target[0]));

        let write_probe_path = self.out_dir.join(".codetracer-writer-init-check");
        fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&write_probe_path)
            .and_then(|_| fs::remove_file(&write_probe_path))
            .map_err(|error| RecorderDiagnostic::writer_initialization_failed(error.to_string()))?;

        self.writer.set_workdir(&current_dir);
        self.writer
            .begin_writing_trace_events(&events_path)
            .map_err(|error| RecorderDiagnostic::writer_initialization_failed(error.to_string()))?;
        self.writer.start(&source_path, Line(1));

        Ok(())
    }

    fn finish(
        &mut self,
        target_exit_code: i32,
        recorded_output: &RecordedOutput,
    ) -> Result<(), RecorderDiagnostic> {
        let runtime_result = self.runtime.read_delivery()?;
        if runtime_result.delivered {
            self.write_runtime_trace_events(&runtime_result)?;
        }
        self.write_recorded_output(recorded_output);
        self.writer.register_special_event(
            EventLogKind::TraceLogEvent,
            "m4",
            &format!(
                "runtime_session delivered={} injection={}",
                runtime_result.delivered, self.prepared_target.injection_decision
            ),
        );
        self.writer
            .finish_writing_trace_events()
            .map_err(|error| RecorderDiagnostic::writer_finalization_failed(error.to_string()))?;
        self.writer
            .write_meta_dat(BINARY_NAME)
            .map_err(|error| RecorderDiagnostic::writer_finalization_failed(error.to_string()))?;
        self.writer
            .close()
            .map_err(|error| RecorderDiagnostic::writer_finalization_failed(error.to_string()))?;

        write_trace_meta_json(self, &runtime_result, target_exit_code)
            .map_err(|error| RecorderDiagnostic::writer_finalization_failed(error.to_string()))
    }

    /// Record what the program wrote, one event per line, so the trace
    /// answers "what did this run print?" on its own. Each stream gets the
    /// kind trace-events.md §"EventLogKind (u8 enum)" assigns it: stdout is
    /// `Write`, stderr is `WriteStderr`. The metadata slot names the stream.
    ///
    /// The events are appended after the runtime's own trace events rather
    /// than interleaved with them: the recorder observes the child's pipes
    /// from outside the BEAM and has no shared clock with the in-VM tracer,
    /// so any claimed interleaving would be invented. Stated here rather
    /// than papered over — see docs/launch-targets.md §"Recorded output".
    ///
    /// This is also where the recorded copy stops being byte-exact:
    /// `from_utf8_lossy` replaces non-UTF-8 bytes, and `lines()` splits on
    /// `\n` while stripping a trailing `\r`, so CRLF output loses its `\r`.
    /// The bytes forwarded to the terminal are unaffected.
    fn write_recorded_output(&mut self, output: &RecordedOutput) {
        for (stream, kind, bytes) in [
            ("stdout", EventLogKind::Write, &output.stdout),
            ("stderr", EventLogKind::WriteStderr, &output.stderr),
        ] {
            if bytes.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(bytes);
            for line in text.lines() {
                self.writer.register_special_event(kind, stream, line);
            }
        }
    }

    fn write_runtime_trace_events(
        &mut self,
        runtime_result: &RuntimeDelivery,
    ) -> Result<(), RecorderDiagnostic> {
        let mut interner = FunctionInterner::new(&self.runtime.trace_functions);
        let location_index = self
            .runtime
            .step_locations
            .iter()
            .map(|location| (location.location_id, location))
            .collect::<HashMap<_, _>>();
        // RS-M8 span bookkeeping.  `thread_switch_points` records the exec
        // index each `thread_switch` event occupies, which is the only thing
        // that moves the writer's notion of "current thread"; it is what makes
        // `contiguous_on_one_thread` a measured fact below rather than a
        // hopeful constant.
        let mut open_web_spans: BTreeMap<u64, OpenWebRequestSpan> = BTreeMap::new();
        let mut settled_web_spans: Vec<RecordedWebRequestSpan> = Vec::new();
        let mut thread_switch_points: Vec<(u64, u64)> = Vec::new();
        let mut current_thread = RUNTIME_THREAD_ID;
        for event in &runtime_result.trace_events {
            match event {
                RuntimeTraceEvent::ThreadStart { thread_id, .. } => {
                    self.writer.register_thread_start(*thread_id);
                }
                RuntimeTraceEvent::ThreadSwitch { thread_id, .. } => {
                    current_thread = *thread_id;
                    thread_switch_points.push((self.writer.next_step_index(), *thread_id));
                    self.writer.register_thread_switch(*thread_id);
                }
                RuntimeTraceEvent::ThreadExit { thread_id, .. } => {
                    self.writer.register_thread_exit(*thread_id);
                }
                RuntimeTraceEvent::Call {
                    module,
                    function,
                    arity,
                    args,
                    source_language,
                    manifest_id,
                    function_key,
                    location_id,
                    clause_id,
                    source_location,
                } => {
                    let function_id = interner.ensure_id(
                        &mut self.writer,
                        module,
                        function,
                        *arity,
                        &self.runtime.source_root,
                        source_location.as_ref(),
                    );
                    let args = args
                        .iter()
                        .enumerate()
                        .map(|(index, value)| {
                            let arg_name = format!("_arg{index}");
                            let trace_value = json_to_trace_value(&mut self.writer, value);
                            self.writer.arg(&arg_name, trace_value)
                        })
                        .collect::<Vec<_>>();
                    if manifest_id.is_some() || location_id.is_some() {
                        let payload = serde_json::json!({
                            "schema": "codetracer.beam.source-location.v1",
                            "module": module,
                            "function": function,
                            "arity": arity,
                            "source_language": source_language,
                            "manifest_id": manifest_id,
                            "function_key": function_key,
                            "location_id": location_id,
                            "clause_id": clause_id,
                            "source_location": source_location,
                        });
                        self.writer.register_special_event(
                            EventLogKind::TraceLogEvent,
                            "beam_source_location",
                            &payload.to_string(),
                        );
                    }
                    self.writer.register_call(function_id, args);
                }
                RuntimeTraceEvent::Step { location_id } => {
                    let Some(location) = location_index.get(location_id) else {
                        return Err(RecorderDiagnostic::writer_finalization_failed(format!(
                            "runtime emitted step for unknown location_id {location_id}"
                        )));
                    };
                    // Scheduler markers before the handler are not a seek
                    // target. Bind each pending span to its first executable
                    // source location on its own process, skipping generated
                    // compiler scaffolding with no original-source mapping.
                    if !location.generated
                        && location.resolution_strategy != "unknown_generated_fallback"
                    {
                        for open in open_web_spans.values_mut() {
                            if open.thread_id == current_thread && !open.has_handler_step {
                                open.start_step = self.writer.next_step_index();
                                open.has_handler_step = true;
                            }
                        }
                    }
                    self.writer.register_step(
                        &location.resolved_source_path,
                        Line(location.resolved_line),
                    );
                }
                RuntimeTraceEvent::Return {
                    return_value: Some(value),
                    ..
                } => {
                    let trace_value = json_to_trace_value(&mut self.writer, value);
                    self.writer.register_return(trace_value);
                }
                RuntimeTraceEvent::Return {
                    return_value: None, ..
                } => {
                    let none_type = self.writer.ensure_type_id(TypeKind::None, "None");
                    self.writer
                        .register_return(ValueRecord::None { type_id: none_type });
                }
                RuntimeTraceEvent::VariableBind {
                    frame_id,
                    runtime_variable_id,
                    slot,
                    slot_template,
                    name,
                    value,
                } => {
                    let trace_value = json_to_trace_value(&mut self.writer, value);
                    self.writer
                        .register_variable_with_full_value(name, trace_value);
                    let payload = serde_json::json!({
                        "schema": "codetracer.beam.variable-binding.v1",
                        "event": "variable_bind",
                        "frame_id": frame_id,
                        "runtime_variable_id": runtime_variable_id,
                        "slot": slot,
                        "slot_template": slot_template,
                        "name": name,
                    });
                    self.writer.register_special_event(
                        EventLogKind::TraceLogEvent,
                        "beam_variable_binding",
                        &payload.to_string(),
                    );
                }
                RuntimeTraceEvent::DropVariables {
                    frame_id,
                    variables,
                } => {
                    let names = variables
                        .iter()
                        .map(|variable| variable.name.clone())
                        .collect::<Vec<_>>();
                    self.writer.drop_variables(&names);
                    let payload = serde_json::json!({
                        "schema": "codetracer.beam.variable-binding.v1",
                        "event": "drop_variables",
                        "frame_id": frame_id,
                        "variables": variables,
                    });
                    self.writer.register_special_event(
                        EventLogKind::TraceLogEvent,
                        "beam_variable_binding",
                        &payload.to_string(),
                    );
                }
                RuntimeTraceEvent::Exception {
                    module,
                    function,
                    arity,
                    class,
                    reason,
                    reason_repr,
                } => {
                    let payload = serde_json::json!({
                        "schema": "codetracer.elixir.exception_from.v1",
                        "module": module,
                        "function": function,
                        "arity": arity,
                        "class": class,
                        "reason": reason,
                        "reason_repr": reason_repr,
                    });
                    self.writer.register_special_event(
                        EventLogKind::Error,
                        "exception_from",
                        &payload.to_string(),
                    );
                }
                RuntimeTraceEvent::Message { payload } => {
                    let content = serde_json::to_string(payload).map_err(|error| {
                        RecorderDiagnostic::writer_finalization_failed(error.to_string())
                    })?;
                    self.writer.register_special_event(
                        EventLogKind::TraceLogEvent,
                        "beam_message",
                        &content,
                    );
                }
                RuntimeTraceEvent::WebRequestStart {
                    span_id,
                    thread_id,
                    pid,
                    wall_ns,
                    metadata,
                } => {
                    // Keep the opening boundary until the first mapped
                    // handler step arrives on this request's own thread.
                    open_web_spans.insert(
                        *span_id,
                        OpenWebRequestSpan {
                            span_id: *span_id,
                            thread_id: *thread_id,
                            pid: pid.clone(),
                            start_wall_ns: *wall_ns,
                            start_step: self.writer.next_step_index(),
                            has_handler_step: false,
                            metadata: metadata.clone(),
                        },
                    );
                }
                RuntimeTraceEvent::WebRequestStop {
                    span_id,
                    wall_ns,
                    metadata,
                    ..
                } => {
                    let Some(open) = open_web_spans.remove(span_id) else {
                        return Err(RecorderDiagnostic::writer_finalization_failed(format!(
                            "runtime emitted web_request_stop for unknown span_id {span_id}"
                        )));
                    };
                    // `next_step_index()` is the index the NEXT event will
                    // take, so the last one already recorded is one less.  A
                    // request that recorded nothing at all collapses to the
                    // single index it started on rather than wrapping around.
                    let end_step = self
                        .writer
                        .next_step_index()
                        .saturating_sub(1)
                        .max(open.start_step);
                    settled_web_spans.push(RecordedWebRequestSpan {
                        end_wall_ns: *wall_ns,
                        end_step,
                        stop_metadata: metadata.clone(),
                        open,
                    });
                }
            }
        }

        self.register_web_request_spans(
            open_web_spans.into_values().collect(),
            settled_web_spans,
            &thread_switch_points,
        )?;

        Ok(())
    }

    /// RS-M8 — publish the recording's web-request spans into `spans.dat`.
    ///
    /// Every span is published twice, exactly as a live middleware would: an
    /// `is_open` record when the request started, and a settled record when it
    /// finished.  Readers apply last-record-wins per `span_id`, so a request
    /// whose process died before it could settle (its stop marker never
    /// reached the sidecar) still shows up — as an in-flight row, which is the
    /// truth about it — instead of vanishing from the panel.
    ///
    /// The three structural bits (`Trace-Spans.md` § 2.4) are *measured* here,
    /// not assumed:
    ///
    /// * `shares_timeline` — always true.  One writer replays the whole
    ///   sidecar into one exec stream, so every span's step range is
    ///   comparable with every other's.
    /// * `contiguous_on_one_thread` — true only when no `thread_switch` inside
    ///   the span's step range moves the writer to a different thread.  A BEAM
    ///   process handles its request start to finish, but the *container's*
    ///   exec stream is shared, so a request that overlapped another one has
    ///   the other one's events interleaved into its range and is not
    ///   contiguous.  A request served while nothing else was in flight is.
    /// * `concurrent_with_siblings` — true when this span's step range
    ///   overlaps another web-request span's.  Cowboy and Bandit spawn a
    ///   process per connection and they genuinely run at the same time, so
    ///   this is normally true under load and false for an idle-server
    ///   request.
    fn register_web_request_spans(
        &mut self,
        still_open: Vec<OpenWebRequestSpan>,
        settled: Vec<RecordedWebRequestSpan>,
        thread_switch_points: &[(u64, u64)],
    ) -> Result<(), RecorderDiagnostic> {
        if still_open.is_empty() && settled.is_empty() {
            return Ok(());
        }

        let ranges = settled
            .iter()
            .map(|span| (span.open.span_id, span.open.start_step, span.end_step))
            .collect::<Vec<_>>();

        let mut records: Vec<SpanRecord> = Vec::new();

        // Open records first, in span-id (i.e. request-arrival) order, so the
        // stream reads like the live sequence it stands in for.
        let mut opens = still_open
            .iter()
            .map(|open| (open.span_id, open))
            .chain(settled.iter().map(|span| (span.open.span_id, &span.open)))
            .collect::<Vec<_>>();
        opens.sort_by_key(|(span_id, _)| *span_id);
        for (_, open) in opens {
            records.push(SpanRecord {
                span_id: open.span_id,
                is_open: true,
                status: SPAN_STATUS_UNKNOWN,
                start_wall_ns: open.start_wall_ns,
                end_wall_ns: 0,
                process_ord: BEAM_PROCESS_ORD,
                thread_id: open.thread_id,
                start_step: open.start_step,
                end_step: 0,
                span_type: WEB_REQUEST_SPAN_TYPE.to_string(),
                label: web_request_label(&open.metadata),
                // In flight: how the interval ends, and whether anything else
                // ran during it, are not yet facts.  Only the timeline claim
                // is already true.
                shares_timeline: true,
                metadata: web_request_metadata(open, &[]),
                ..SpanRecord::default()
            });
        }

        for span in &settled {
            let metadata = web_request_metadata(&span.open, &span.stop_metadata);
            let status_code = metadata
                .iter()
                .find(|(key, _)| key == "http.status_code")
                .and_then(|(_, value)| value.parse::<u32>().ok())
                .unwrap_or(0);
            let concurrent = ranges.iter().any(|(other_id, other_start, other_end)| {
                *other_id != span.open.span_id
                    && *other_start <= span.end_step
                    && span.open.start_step <= *other_end
            });
            let contiguous = !thread_switch_points.iter().any(|(index, thread_id)| {
                *index >= span.open.start_step
                    && *index <= span.end_step
                    && *thread_id != span.open.thread_id
            });
            records.push(SpanRecord {
                span_id: span.open.span_id,
                is_open: false,
                status: if status_code >= 400 {
                    SPAN_STATUS_ERROR
                } else {
                    SPAN_STATUS_OK
                },
                start_wall_ns: span.open.start_wall_ns,
                end_wall_ns: span.end_wall_ns,
                process_ord: BEAM_PROCESS_ORD,
                thread_id: span.open.thread_id,
                start_step: span.open.start_step,
                end_step: span.end_step,
                span_type: WEB_REQUEST_SPAN_TYPE.to_string(),
                label: web_request_label(&metadata),
                contiguous_on_one_thread: contiguous,
                shares_timeline: true,
                concurrent_with_siblings: concurrent,
                metadata,
                ..SpanRecord::default()
            });
        }

        for record in &records {
            self.writer.register_span(record).map_err(|error| {
                RecorderDiagnostic::writer_finalization_failed(format!(
                    "failed to register web-request span {}: {error}",
                    record.span_id
                ))
            })?;
        }

        Ok(())
    }
}

#[derive(Clone, Debug)]
struct RuntimeSession {
    mode: RuntimeMode,
    session_file: PathBuf,
    runtime_ebin: Option<PathBuf>,
    instrumented_ebin: Option<PathBuf>,
    source_root: PathBuf,
    source_paths: Vec<PathBuf>,
    copied_sources: Vec<CopiedSource>,
    manifests: Vec<ManifestArtifact>,
    source_maps: Vec<SourceMapArtifact>,
    transformed_form_dumps: Vec<TransformedFormsDump>,
    trace_functions: Vec<TraceFunctionSpec>,
    step_locations: Vec<TraceLocationSpec>,
    /// Standalone `.ex`/`.exs` programs compiled outside a Mix project, with
    /// the generated entry script `prepare_elixir_target` runs in place of
    /// the original file. Empty for every other launch target.
    elixir_entries: Vec<ElixirEntry>,
    capture_messages: bool,
    /// M16: tracer-backend selection (default `process`).
    tracer_backend: TracerBackend,
    /// M16: optional queue-size cap for the native backend.
    tracer_queue_limit: Option<u64>,
    /// M16: optional overflow policy for the native backend.
    tracer_overflow_policy: Option<OverflowPolicy>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RuntimeMode {
    Beam,
    NonBeam,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CopiedSource {
    source_path: String,
    bundle_path: String,
    build_path: String,
    project_relative_path: String,
    trace_copy_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ManifestArtifact {
    module: String,
    manifest_id: String,
    encoding: String,
    schema: String,
    build_path: String,
    trace_copy_path: String,
    #[serde(skip_serializing, default)]
    runtime_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SourceMapArtifact {
    source_language: String,
    generated_build_path: String,
    original_build_path: String,
    trace_copy_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct TransformedFormsDump {
    module: String,
    format: String,
    build_path: String,
    trace_copy_path: String,
    #[serde(skip_serializing, default)]
    runtime_path: String,
}

#[derive(Debug)]
struct RuntimeDelivery {
    delivered: bool,
    root_thread_id: u64,
    root_pid: Option<String>,
    trace_events: Vec<RuntimeTraceEvent>,
}

#[derive(Debug, Deserialize)]
struct RuntimeSidecarEvent {
    event: String,
    thread_id: Option<u64>,
    pid: Option<String>,
    root_pid: Option<String>,
    module: Option<String>,
    function: Option<String>,
    arity: Option<u32>,
    args: Option<Vec<serde_json::Value>>,
    return_value: Option<serde_json::Value>,
    class: Option<String>,
    reason: Option<serde_json::Value>,
    reason_repr: Option<String>,
    frame_id: Option<u64>,
    runtime_variable_id: Option<u64>,
    slot: Option<u32>,
    slot_template: Option<String>,
    name: Option<String>,
    value: Option<serde_json::Value>,
    variables: Option<Vec<RuntimeDroppedVariable>>,
    schema: Option<String>,
    direction: Option<String>,
    trace_tag: Option<String>,
    tag: Option<String>,
    sender_pid: Option<String>,
    sender_thread_id: Option<u64>,
    recipient_pid: Option<String>,
    recipient_thread_id: Option<u64>,
    message_format: Option<String>,
    message_repr: Option<String>,
    message_truncated: Option<bool>,
    manifest_id: Option<String>,
    function_key: Option<String>,
    location_id: Option<u32>,
    clause_id: Option<u32>,
    source_location: Option<ResolvedSourceLocation>,
    source_language: Option<String>,
    // RS-M8 web-request span markers.  `metadata` is an array of two-element
    // arrays rather than an object because span metadata order is part of the
    // contract all the way to the Request Panel.
    span_id: Option<u64>,
    wall_ns: Option<u64>,
    metadata: Option<Vec<(String, String)>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct TraceLocationSpec {
    module: String,
    source_path: PathBuf,
    location_id: u32,
    resolved_source_path: PathBuf,
    resolved_line: i64,
    resolved_column: Option<u32>,
    resolution_strategy: String,
    trace_copy_path: String,
    generated: bool,
}

#[derive(Debug)]
struct InstrumentationArtifacts {
    ebin_dir: Option<PathBuf>,
    locations: Vec<TraceLocationSpec>,
    variable_slot_templates: Vec<ManifestVariableSlotTemplate>,
    dumps: Vec<TransformedFormsDump>,
}

#[derive(Debug, Deserialize)]
struct StepLocationsFile {
    schema: String,
    module: String,
    source_path: String,
    #[serde(default)]
    variable_slot_templates: Vec<RawVariableSlotTemplate>,
    locations: Vec<RawStepLocation>,
}

#[derive(Debug, Deserialize)]
struct RawStepLocation {
    id: u32,
    source_path: String,
    line: i64,
    column: Option<u32>,
    generated: bool,
}

#[derive(Debug, Deserialize)]
struct RawVariableSlotTemplate {
    function_key: String,
    slot: u32,
    name: String,
    source: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct TraceFunctionSpec {
    module: String,
    function: String,
    arity: u32,
    kind: String,
    source_path: PathBuf,
    line: i64,
    manifest_id: String,
    function_key: String,
    location_id: u32,
    clause_id: u32,
    resolved_source_path: PathBuf,
    resolved_line: i64,
    resolved_column: Option<u32>,
    resolution_strategy: String,
    trace_copy_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ResolvedSourceLocation {
    build_path: String,
    trace_copy_path: String,
    line: i64,
    column: Option<u32>,
    resolution: String,
}

#[derive(Clone, Debug)]
enum RuntimeTraceEvent {
    ThreadStart {
        thread_id: u64,
    },
    ThreadSwitch {
        thread_id: u64,
    },
    ThreadExit {
        thread_id: u64,
    },
    Call {
        module: String,
        function: String,
        arity: u32,
        args: Vec<serde_json::Value>,
        source_language: Option<String>,
        manifest_id: Option<String>,
        function_key: Option<String>,
        location_id: Option<u32>,
        clause_id: Option<u32>,
        source_location: Option<ResolvedSourceLocation>,
    },
    Step {
        location_id: u32,
    },
    Return {
        return_value: Option<serde_json::Value>,
    },
    VariableBind {
        frame_id: u64,
        runtime_variable_id: u64,
        slot: u32,
        slot_template: String,
        name: String,
        value: serde_json::Value,
    },
    DropVariables {
        frame_id: u64,
        variables: Vec<RuntimeDroppedVariable>,
    },
    Exception {
        module: String,
        function: String,
        arity: u32,
        class: String,
        reason: serde_json::Value,
        reason_repr: String,
    },
    Message {
        payload: BeamMessagePayload,
    },
    /// RS-M8.  A request-handling process told the session that a web request
    /// started.  The marker itself produces no exec-stream event; replaying it
    /// samples the writer's step counter, which is what binds the span to the
    /// container.
    WebRequestStart {
        span_id: u64,
        thread_id: u64,
        pid: String,
        wall_ns: u64,
        metadata: Vec<(String, String)>,
    },
    /// The stop marker carries no coordinate of its own: a span is bound to
    /// the process that OPENED it, so the pid and thread id on this sidecar
    /// line are only there for a human reading the raw session file.
    WebRequestStop {
        span_id: u64,
        wall_ns: u64,
        metadata: Vec<(String, String)>,
    },
}

/// RS-M8.  `span_type` for an HTTP request interval, per
/// `codetracer-specs/Planned-Features/Trace-Spans.md` § 2.1.
const WEB_REQUEST_SPAN_TYPE: &str = "web-request";

/// RS-M8.  Ordinal into the container's process table.
///
/// **BEAM processes are not container processes.** A span's coordinate is
/// `(process_ord, thread_id, step range)`; the BEAM recorder records one OS
/// process (the `beam.smp` the recorder launched) and maps each *BEAM* process
/// onto a container **thread** — `codetracer_session:ensure_pid_thread/3`
/// mints a thread id per pid and the replay turns those into
/// `register_thread_start` / `register_thread_switch`.  So every web-request
/// span in a BEAM recording names the primary process and distinguishes
/// requests by `thread_id`.  The BEAM pid itself is carried as `beam.pid`
/// metadata, since a container thread id is not something an Elixir developer
/// can look up in `observer`.
const BEAM_PROCESS_ORD: u64 = 0;

/// RS-M8.  A `web_request_start` marker that has been replayed but whose
/// matching stop has not been seen yet.
#[derive(Clone, Debug)]
struct OpenWebRequestSpan {
    span_id: u64,
    thread_id: u64,
    pid: String,
    start_wall_ns: u64,
    start_step: u64,
    has_handler_step: bool,
    metadata: Vec<(String, String)>,
}

/// RS-M8.  A web-request span whose stop marker has been replayed.
#[derive(Clone, Debug)]
struct RecordedWebRequestSpan {
    open: OpenWebRequestSpan,
    end_wall_ns: u64,
    end_step: u64,
    stop_metadata: Vec<(String, String)>,
}

/// RS-M8.  The panel's row label: `"GET /api/users"`.
fn web_request_label(metadata: &[(String, String)]) -> String {
    let lookup = |key: &str| {
        metadata
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    };
    let method = lookup("http.method");
    let url = lookup("http.url");
    if method.is_empty() {
        url.to_string()
    } else {
        format!("{method} {url}")
    }
}

/// RS-M8.  Merge the start and stop metadata a middleware supplied and append
/// the process coordinate the *session* observed.
///
/// `beam.pid` and `beam.thread_id` come from the sidecar rather than from the
/// middleware on purpose: they are what
/// `codetracer_session:ensure_event_thread/3` actually bound the span to, so a
/// middleware cannot misreport them.
fn web_request_metadata(
    open: &OpenWebRequestSpan,
    stop_metadata: &[(String, String)],
) -> Vec<(String, String)> {
    let mut metadata = open.metadata.clone();
    for (key, value) in stop_metadata {
        match metadata.iter_mut().find(|(existing, _)| existing == key) {
            Some(slot) => slot.1 = value.clone(),
            None => metadata.push((key.clone(), value.clone())),
        }
    }
    for (key, value) in [
        ("beam.pid".to_string(), open.pid.clone()),
        ("beam.thread_id".to_string(), open.thread_id.to_string()),
        (
            "beam.handler_step_available".to_string(),
            open.has_handler_step.to_string(),
        ),
    ] {
        match metadata.iter_mut().find(|(existing, _)| *existing == key) {
            Some(slot) => slot.1 = value,
            None => metadata.push((key, value)),
        }
    }
    metadata
}

#[derive(Clone, Debug, Serialize)]
struct BeamMessagePayload {
    schema: String,
    direction: String,
    trace_tag: String,
    tag: String,
    sender_pid: Option<String>,
    sender_thread_id: Option<u64>,
    recipient_pid: Option<String>,
    recipient_thread_id: Option<u64>,
    message_format: String,
    message_repr: String,
    message_truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RuntimeDroppedVariable {
    runtime_variable_id: u64,
    slot: u32,
    slot_template: String,
    name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SparseSourceMap {
    schema: String,
    source_language: String,
    generated_path: String,
    original_path: String,
    mappings: Vec<SparseSourceMapEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SparseSourceMapEntry {
    generated_line: i64,
    generated_column: Option<u32>,
    original_line: i64,
    original_column: Option<u32>,
    reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ModuleManifest {
    schema: String,
    encoding: String,
    manifest_id: String,
    module: ManifestModuleIdentity,
    functions: Vec<ManifestFunction>,
    locations: Vec<ManifestLocation>,
    clauses: Vec<ManifestClause>,
    variable_slot_templates: Vec<ManifestVariableSlotTemplate>,
    traceable_mfas: Vec<ManifestMfa>,
    source_maps: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManifestModuleIdentity {
    name: String,
    source_language: String,
    build_path: String,
    project_relative_path: String,
    trace_copy_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManifestFunction {
    key: String,
    name: String,
    arity: u32,
    visibility: String,
    location_id: u32,
    clause_ids: Vec<u32>,
    traceable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManifestLocation {
    id: u32,
    build_path: String,
    project_relative_path: String,
    trace_copy_path: String,
    line: i64,
    column: Option<u32>,
    resolution: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManifestClause {
    id: u32,
    function_key: String,
    location_id: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManifestVariableSlotTemplate {
    function_key: String,
    slot: u32,
    name: String,
    source: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManifestMfa {
    module: String,
    function: String,
    arity: u32,
}

impl RuntimeSession {
    fn prepare(options: &RecordOptions) -> Result<Self, RecorderDiagnostic> {
        let source_root = env::current_dir().map_err(|error| {
            RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "failed to read current directory: {error}"
            ))
        })?;
        let mode = if is_beam_target(&options.target[0]) {
            RuntimeMode::Beam
        } else {
            RuntimeMode::NonBeam
        };
        if mode == RuntimeMode::Beam {
            if let Some(build_dir) = &options.build_dir {
                return Self::prepare_from_standalone_build(options, build_dir);
            }
            if !options.source_dirs.is_empty() {
                let build_dir = default_standalone_build_dir();
                let build_options = BuildOptions {
                    build_dir: build_dir.clone(),
                    source_dirs: options.source_dirs.clone(),
                    source_maps: options.source_maps.clone(),
                    include_modules: options.include_modules.clone(),
                    exclude_modules: options.exclude_modules.clone(),
                    target_command: Some(options.target[0].clone()),
                };
                let build = prepare_standalone_build(&build_options)?;
                write_standalone_build_summary(&build_dir, "record", &build)
                    .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;
                return Self::prepare_from_standalone_build(options, &build_dir);
            }
        }
        // A plain `record -- mix run` must use the same Elixir abstract-forms
        // pipeline as `mix compile.codetracer`; source scanning alone gives
        // call records but no executable handler steps to seek to.
        if mode == RuntimeMode::Beam && target_program_name(&options.target[0]) == "mix" {
            let build_dir = options.out_dir.join("mix_build");
            let source_map = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("lib/codetracer_beam_recorder/elixir_source_map.ex");
            let patterns = |values: &[String]| {
                format!(
                    "[{}]",
                    values
                        .iter()
                        .map(|value| elixir_string(value))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            let expression = format!(
                "Code.require_file({source_map}); CodetracerBeamRecorder.ElixirSourceMap.build_mix_project(build_dir: {build_dir}, include_modules: {include}, exclude_modules: {exclude})",
                source_map = elixir_string(&source_map.display().to_string()),
                build_dir = elixir_string(&build_dir.display().to_string()),
                include = patterns(&options.include_modules),
                exclude = patterns(&options.exclude_modules),
            );
            let output = run_beam_tool(
                &options.target[0],
                &["run", "--no-start", "--no-compile", "-e", &expression],
            )
            .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;
            if !output.status.success() {
                return Err(RecorderDiagnostic::compile_failed(format!(
                    "Mix instrumentation failed: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                )));
            }
            return Self::prepare_from_standalone_build(options, &build_dir);
        }
        let source_paths = if mode == RuntimeMode::Beam {
            discover_source_paths(&source_root)
                .map_err(|error| RecorderDiagnostic::runtime_bootstrap_failed(error.to_string()))?
        } else {
            Vec::new()
        };
        let discovered_source_maps = if mode == RuntimeMode::Beam {
            discover_source_maps(&source_root)
                .map_err(|error| RecorderDiagnostic::runtime_bootstrap_failed(error.to_string()))?
        } else {
            Vec::new()
        };
        let trace_functions = if mode == RuntimeMode::Beam {
            discover_trace_functions(&source_root, &source_paths, &discovered_source_maps)
                .map_err(|error| RecorderDiagnostic::runtime_bootstrap_failed(error.to_string()))?
        } else {
            Vec::new()
        };
        let copied_sources = if mode == RuntimeMode::Beam {
            copy_sources(&options.out_dir, &source_root, &source_paths)
                .map_err(|error| RecorderDiagnostic::runtime_bootstrap_failed(error.to_string()))?
        } else {
            Vec::new()
        };
        let session_file = options.out_dir.join("runtime_session.jsonl");
        let runtime_ebin = if mode == RuntimeMode::Beam {
            Some(
                compile_runtime_app(&options.out_dir, &options.target[0]).map_err(|error| {
                    RecorderDiagnostic::runtime_bootstrap_failed(error.to_string())
                })?,
            )
        } else {
            None
        };
        let instrumentation = if mode == RuntimeMode::Beam {
            let runtime_ebin = runtime_ebin.as_ref().ok_or_else(|| {
                RecorderDiagnostic::runtime_bootstrap_failed(
                    "missing compiled runtime ebin before instrumentation",
                )
            })?;
            instrument_erlang_sources(
                &options.out_dir,
                &source_root,
                &source_paths,
                runtime_ebin,
                &discovered_source_maps,
                None,
            )
            .map_err(|error| RecorderDiagnostic::runtime_bootstrap_failed(error.to_string()))?
        } else {
            InstrumentationArtifacts {
                ebin_dir: None,
                locations: Vec::new(),
                variable_slot_templates: Vec::new(),
                dumps: Vec::new(),
            }
        };
        let (manifests, source_maps) = if mode == RuntimeMode::Beam {
            write_recorder_metadata(
                &options.out_dir,
                &source_root,
                &trace_functions,
                &instrumentation.locations,
                &instrumentation.variable_slot_templates,
                &discovered_source_maps,
                &instrumentation.dumps,
            )
            .map_err(|error| RecorderDiagnostic::runtime_bootstrap_failed(error.to_string()))?
        } else {
            (Vec::new(), Vec::new())
        };

        // THE GUARD (non-standalone path). A BEAM target that produced no
        // traceable functions would record its own lifecycle and nothing
        // else — the "exited 0 having recorded nothing" failure this
        // recorder must never repeat. Say so, and say where we looked.
        if mode == RuntimeMode::Beam && trace_functions.is_empty() {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "BEAM target '{target}' produced no traceable functions: discovered {count} \
                 source file(s) under {root}. Pass --source-dir <dir> (or --build-dir <dir>) so \
                 the recorder can find and instrument the program's sources; recording would \
                 otherwise capture none of the program.",
                target = options.target[0],
                count = source_paths.len(),
                root = source_root.display(),
            )));
        }

        Ok(Self {
            mode,
            session_file,
            runtime_ebin,
            instrumented_ebin: instrumentation.ebin_dir,
            source_root,
            source_paths,
            copied_sources,
            manifests,
            source_maps,
            transformed_form_dumps: instrumentation.dumps,
            trace_functions,
            step_locations: instrumentation.locations,
            elixir_entries: Vec::new(),
            capture_messages: options.capture_messages,
            tracer_backend: options.tracer_backend,
            tracer_queue_limit: options.tracer_queue_limit,
            tracer_overflow_policy: options.tracer_overflow_policy,
        })
    }

    fn prepare_from_standalone_build(
        options: &RecordOptions,
        build_dir: &Path,
    ) -> Result<Self, RecorderDiagnostic> {
        let build = read_standalone_build_summary(build_dir)?;
        // THE GUARD (prebuilt path). A summary with no traceable functions
        // cannot produce a recording of the program, only of its lifecycle.
        if build.trace_functions.is_empty() {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "standalone build at {} declares no traceable functions: rebuild it with \
                 `codetracer-beam-recorder compile --build-dir <dir> --source-dir <dir>`; \
                 recording against it would capture none of the program",
                build_dir.display()
            )));
        }
        copy_standalone_metadata_artifacts(&build, &options.out_dir)
            .map_err(|error| RecorderDiagnostic::runtime_bootstrap_failed(error.to_string()))?;
        let copied_sources =
            copy_sources(&options.out_dir, &build.source_root, &build.source_paths)
                .map_err(|error| RecorderDiagnostic::runtime_bootstrap_failed(error.to_string()))?;
        let runtime_ebin = compile_runtime_app(build_dir, &options.target[0])
            .map_err(|error| RecorderDiagnostic::runtime_bootstrap_failed(error.to_string()))?;
        Ok(Self {
            mode: RuntimeMode::Beam,
            session_file: options.out_dir.join("runtime_session.jsonl"),
            runtime_ebin: Some(runtime_ebin),
            instrumented_ebin: Some(build.instrumented_ebin),
            source_root: build.source_root,
            source_paths: build.source_paths,
            copied_sources,
            manifests: build.manifests,
            source_maps: build.source_maps,
            transformed_form_dumps: build.transformed_form_dumps,
            trace_functions: build.trace_functions,
            step_locations: build.step_locations,
            elixir_entries: build.elixir_entries,
            capture_messages: options.capture_messages,
            tracer_backend: options.tracer_backend,
            tracer_queue_limit: options.tracer_queue_limit,
            tracer_overflow_policy: options.tracer_overflow_policy,
        })
    }

    fn prepare_target(
        &self,
        options: &RecordOptions,
    ) -> Result<PreparedTarget, RecorderDiagnostic> {
        let target = &options.target;
        if self.mode == RuntimeMode::NonBeam {
            return Ok(PreparedTarget::plain(target.to_vec()));
        }

        let Some(runtime_ebin) = &self.runtime_ebin else {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(
                "missing compiled runtime ebin directory",
            ));
        };
        // Keep configuration out of argv: the function/source/manifest lists
        // can exceed Linux's per-argument limit even for ordinary projects.
        // Both Erlang and Elixir consult this same complete Erlang term.
        let options_path = self.runtime_options_path();
        fs::write(
            &options_path,
            format!("{}.\n", erlang_runtime_options(self)),
        )
        .map_err(|error| {
            RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "failed to write runtime options at {}: {error}",
                options_path.display()
            ))
        })?;
        let command_name = target_program_name(&target[0]);
        let mut prepared = match command_name.as_str() {
            "mix" => self.prepare_mix_target(target, runtime_ebin),
            "erl" => self.prepare_erl_target(target, runtime_ebin, options.root_mfa.as_ref()),
            "rebar3" => self.prepare_rebar3_target(target, runtime_ebin),
            "elixir" => self.prepare_elixir_target(target),
            "escript" => self.prepare_escript_target(target, runtime_ebin),
            other => Err(RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "unsupported BEAM target for M4 runtime injection: {other} \
                 (supported: {supported})",
                supported = BEAM_TARGET_COMMANDS.join(", ")
            ))),
        }?;
        prepared.env.extend(value_limit_env(&options.value_limits));
        Ok(prepared)
    }

    fn runtime_options_path(&self) -> PathBuf {
        self.session_file.with_file_name("runtime_options.term")
    }

    fn prepare_mix_target(
        &self,
        target: &[String],
        _runtime_ebin: &Path,
    ) -> Result<PreparedTarget, RecorderDiagnostic> {
        let mut prepared = PreparedTarget::plain(target.to_vec());
        let expression_index = prepared
            .args
            .iter()
            .position(|arg| arg == "-e" || arg == "--eval")
            .ok_or_else(|| {
                RecorderDiagnostic::runtime_bootstrap_failed(
                    "M4 Mix injection requires a mix run -e/--eval target expression",
                )
            })?;
        let Some(expression) = prepared.args.get(expression_index + 1).cloned() else {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(
                "Mix -e/--eval is missing an expression to wrap",
            ));
        };
        prepared.args[expression_index + 1] = wrap_elixir_expression(&expression, self);
        prepared.injection_decision =
            "Mix M4 injection: wrap mix run -e/--eval with code.add_patha for the compiled runtime ebin plus start_session/stop_session".to_string();
        Ok(prepared)
    }

    fn prepare_erl_target(
        &self,
        target: &[String],
        runtime_ebin: &Path,
        root_mfa: Option<&RootMfa>,
    ) -> Result<PreparedTarget, RecorderDiagnostic> {
        let mut args = target[1..].to_vec();
        let (module, function) = if let Some(root_mfa) = root_mfa {
            remove_root_mfa_start(&mut args, root_mfa);
            (root_mfa.module.clone(), root_mfa.function.clone())
        } else {
            let Some((module, function)) = extract_erl_start_function(&mut args) else {
                return Err(RecorderDiagnostic::runtime_bootstrap_failed(
                    "plain erl injection requires -s Module Function or --root-mfa module:function/arity",
                ));
            };
            (module, function)
        };
        remove_erl_init_stop(&mut args);
        args.push("-pa".to_string());
        args.push(runtime_ebin.display().to_string());
        if let Some(instrumented_ebin) = &self.instrumented_ebin {
            args.push("-pa".to_string());
            args.push(instrumented_ebin.display().to_string());
        }
        args.push("-eval".to_string());
        args.push(wrap_erlang_entrypoint(&module, &function, "[]", self));

        Ok(PreparedTarget {
            command: target[0].clone(),
            args,
            env: Vec::new(),
            injection_decision:
                "plain erl M4 injection plus M8 instrumentation: add -pa compiled runtime ebin and instrumented ebin, replace -s entrypoint/-s init stop with an -eval wrapper that starts and stops the runtime session"
                    .to_string(),
            entry_module: Some(module),
        })
    }

    /// M4 runtime injection for `elixir <program>.ex [args]` — the launch
    /// command `codetracer/src/ct/trace/recorder_dispatch.nim` builds for a
    /// single-file Elixir recording (`LangElixir`).
    ///
    /// The program is NOT re-run as a script. Running `elixir foo.ex` would
    /// recompile `foo.ex` in the target VM and shadow the instrumented
    /// modules the build already produced, so the recording would capture
    /// nothing again — differently, but just as silently. Instead the
    /// standalone build split the file ahead of time (see
    /// `run_standalone_elixir_build`): its module definitions are already
    /// compiled and instrumented into the instrumented ebin, and its
    /// TOP-LEVEL expressions were written to a generated entry script.
    /// This runs that entry script through `elixir -e`, wrapped exactly like
    /// a `mix run -e` expression: `code.add_patha` for the runtime and
    /// instrumented ebins, then `start_session` / `stop_session` around it.
    fn prepare_elixir_target(
        &self,
        target: &[String],
    ) -> Result<PreparedTarget, RecorderDiagnostic> {
        let Some(program) = target.get(1) else {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(
                "the `elixir` launch target requires a program: `-- elixir <program>.ex`",
            ));
        };
        if program.starts_with('-') {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "the `elixir` launch target records a single program file, but the first \
                 argument is the option '{program}'; use `-- mix run -e <expression>` for a \
                 Mix project instead"
            )));
        }
        let program_path = normalize_build_path(Path::new(program));
        let entry = self
            .elixir_entries
            .iter()
            .find(|entry| normalize_build_path(&entry.source_path) == program_path)
            .ok_or_else(|| {
                RecorderDiagnostic::runtime_bootstrap_failed(format!(
                    "{} was not part of the instrumented standalone Elixir build \
                     (built programs: {built}). Pass --source-dir <the program's directory> so \
                     the recorder compiles and instruments it.",
                    program_path.display(),
                    built = if self.elixir_entries.is_empty() {
                        "<none>".to_string()
                    } else {
                        self.elixir_entries
                            .iter()
                            .map(|entry| entry.source_path.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                ))
            })?;
        if self.instrumented_ebin.is_none() {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "no instrumented ebin for {}: the recording would capture none of the program",
                program_path.display()
            )));
        }

        let entry_expression = format!(
            "Code.require_file({})",
            elixir_string(&entry.entry_path.display().to_string())
        );
        let mut args = vec![
            "-e".to_string(),
            wrap_elixir_expression(&entry_expression, self),
        ];
        // Extra arguments the caller put after the program keep reaching the
        // program as `System.argv/0`; `--` stops `elixir`'s own option parsing.
        if target.len() > 2 {
            args.push("--".to_string());
            args.extend(target[2..].iter().cloned());
        }

        Ok(PreparedTarget {
            command: target[0].clone(),
            args,
            env: Vec::new(),
            injection_decision: format!(
                "elixir M4 injection: run the generated entry script {} through `elixir -e` \
                 with code.add_patha for the compiled runtime ebin and the instrumented ebin, \
                 wrapped in start_session/stop_session; the program's {module_count} module(s) \
                 were compiled and instrumented ahead of time",
                entry.entry_path.display(),
                module_count = entry.modules.len()
            ),
            entry_module: None,
        })
    }

    /// M4 runtime injection for `escript <program>.erl [args]` — the launch
    /// command the desktop core builds for a single-file Erlang recording
    /// (`LangErlang`).
    ///
    /// `escript` compiles the `.erl` source itself and calls `main/1`, and it
    /// offers no way to put an ebin on the code path (its emulator flags come
    /// from the script's own `%%!` line, which we must not rewrite). So the
    /// prepared target switches the launcher to `erl`, which is what `escript`
    /// is a thin wrapper over, and reproduces its contract exactly:
    /// `Module:main(Args)` with the same argument list, run with the runtime
    /// and instrumented ebins on the code path and inside a recording session.
    fn prepare_escript_target(
        &self,
        target: &[String],
        runtime_ebin: &Path,
    ) -> Result<PreparedTarget, RecorderDiagnostic> {
        let Some(program) = target.get(1) else {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(
                "the `escript` launch target requires a program: `-- escript <program>.erl`",
            ));
        };
        let program_path = Path::new(program);
        if program_path.extension().and_then(|value| value.to_str()) != Some("erl") {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "the `escript` launch target only records `.erl` sources, got {program}. \
                 An escript archive or a shebang script carries no instrumentable source the \
                 recorder can compile; record the project with `-- rebar3 shell --eval …` or \
                 the module with `-- erl -s <module> <function>` instead."
            )));
        }
        let module = program_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| {
                RecorderDiagnostic::runtime_bootstrap_failed(format!(
                    "cannot derive an Erlang module name from {program}"
                ))
            })?
            .to_string();

        let Some(instrumented_ebin) = &self.instrumented_ebin else {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "no instrumented ebin for {program}: the recording would capture none of the \
                 program. Pass --source-dir <the program's directory>."
            )));
        };
        let instrumented_beam = instrumented_ebin.join(format!("{module}.beam"));
        if !instrumented_beam.is_file() {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(format!(
                "{program} was not instrumented: expected {} in the instrumented ebin. \
                 Pass --source-dir <the program's directory> so the recorder compiles it.",
                instrumented_beam.display()
            )));
        }

        let script_args = target[2..].to_vec();
        let mut args = vec![
            "-noshell".to_string(),
            "-pa".to_string(),
            runtime_ebin.display().to_string(),
            "-pa".to_string(),
            instrumented_ebin.display().to_string(),
            "-eval".to_string(),
            // escript's entry point is `main/1`, and its single argument is
            // the script's argument LIST — so the `apply/3` argument list has
            // exactly one element, which is itself a list of strings.
            wrap_erlang_entrypoint(
                &module,
                "main",
                &format!("[{}]", erlang_string_vec(&script_args)),
                self,
            ),
        ];
        // `escript` gives the script the emulator's own `-extra` arguments as
        // well; keep them reachable through `init:get_plain_arguments/0`.
        if !script_args.is_empty() {
            args.push("-extra".to_string());
            args.extend(script_args);
        }

        Ok(PreparedTarget {
            // `escript` cannot take `-pa`; `erl` is the emulator it wraps.
            command: "erl".to_string(),
            args,
            env: Vec::new(),
            injection_decision: format!(
                "escript M4 injection: run the instrumented {module}:main/1 under `erl -noshell` \
                 with -pa for the compiled runtime ebin and the instrumented ebin, inside an \
                 -eval wrapper that starts and stops the runtime session"
            ),
            entry_module: Some(module),
        })
    }

    fn prepare_rebar3_target(
        &self,
        target: &[String],
        _runtime_ebin: &Path,
    ) -> Result<PreparedTarget, RecorderDiagnostic> {
        let mut prepared = PreparedTarget::plain(target.to_vec());
        let Some(shell_index) = prepared.args.iter().position(|arg| arg == "shell") else {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(
                "Rebar3 injection requires a rebar3 shell target",
            ));
        };
        let eval_index = prepared
            .args
            .iter()
            .enumerate()
            .skip(shell_index + 1)
            .find_map(|(index, arg)| {
                if arg == "--eval" {
                    Some(index)
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                RecorderDiagnostic::runtime_bootstrap_failed(
                    "Rebar3 shell injection requires --eval so the runtime can start and stop deterministically",
                )
            })?;
        let Some(expression) = prepared.args.get(eval_index + 1).cloned() else {
            return Err(RecorderDiagnostic::runtime_bootstrap_failed(
                "Rebar3 shell --eval is missing an expression to wrap",
            ));
        };
        prepared.args[eval_index + 1] = wrap_rebar3_shell_eval(&expression, self);
        prepared.injection_decision =
            "Rebar3 M13 injection: run a real rebar3 shell under the codetrace profile, add runtime and isolated instrumented ebin paths, wrap shell --eval with start_session/stop_session, then halt"
                .to_string();
        Ok(prepared)
    }

    fn read_delivery(&self) -> Result<RuntimeDelivery, RecorderDiagnostic> {
        if self.mode == RuntimeMode::NonBeam {
            return Ok(RuntimeDelivery {
                delivered: false,
                root_thread_id: RUNTIME_THREAD_ID,
                root_pid: None,
                trace_events: Vec::new(),
            });
        }

        let text = fs::read_to_string(&self.session_file).map_err(|error| {
            RecorderDiagnostic::writer_finalization_failed(format!(
                "runtime session sidecar was not written at {}: {error}",
                self.session_file.display()
            ))
        })?;
        let mut saw_start = false;
        let mut saw_switch = false;
        let mut saw_exit = false;
        let mut delivered = false;
        let mut root_pid = None;
        let root_thread_id = RUNTIME_THREAD_ID;
        let mut trace_events = Vec::new();

        for (line_number, line) in text.lines().enumerate() {
            let event: RuntimeSidecarEvent = serde_json::from_str(line).map_err(|error| {
                RecorderDiagnostic::writer_finalization_failed(format!(
                    "invalid runtime session JSON on line {}: {error}",
                    line_number + 1
                ))
            })?;
            match event.event.as_str() {
                "thread_start" => {
                    let thread_id = event.thread_id.unwrap_or(root_thread_id);
                    if thread_id == root_thread_id {
                        saw_start = true;
                        root_pid = event.root_pid.clone().or(event.pid.clone());
                    }
                    trace_events.push(RuntimeTraceEvent::ThreadStart { thread_id });
                }
                "thread_switch" => {
                    let thread_id = event.thread_id.unwrap_or(root_thread_id);
                    if thread_id == root_thread_id {
                        saw_switch = true;
                    }
                    trace_events.push(RuntimeTraceEvent::ThreadSwitch { thread_id });
                }
                "thread_exit" => {
                    let thread_id = event.thread_id.unwrap_or(root_thread_id);
                    if thread_id == root_thread_id {
                        saw_exit = true;
                    }
                    trace_events.push(RuntimeTraceEvent::ThreadExit { thread_id });
                }
                "trace_delivered" => delivered = true,
                "step" => {
                    trace_events.push(RuntimeTraceEvent::Step {
                        location_id: event.location_id.ok_or_else(|| {
                            RecorderDiagnostic::writer_finalization_failed(format!(
                                "runtime sidecar line {} missing required field location_id",
                                line_number + 1
                            ))
                        })?,
                    });
                }
                "call" => {
                    trace_events.push(RuntimeTraceEvent::Call {
                        module: require_sidecar_string(&event, "module", line_number + 1)?,
                        function: require_sidecar_string(&event, "function", line_number + 1)?,
                        arity: require_sidecar_u32(&event, "arity", line_number + 1)?,
                        args: event.args.unwrap_or_default(),
                        source_language: event.source_language,
                        manifest_id: event.manifest_id,
                        function_key: event.function_key,
                        location_id: event.location_id,
                        clause_id: event.clause_id,
                        source_location: event.source_location,
                    });
                }
                "return_from" => {
                    trace_events.push(RuntimeTraceEvent::Return {
                        return_value: event.return_value,
                    });
                }
                "variable_bind" => {
                    trace_events.push(RuntimeTraceEvent::VariableBind {
                        frame_id: event.frame_id.ok_or_else(|| {
                            RecorderDiagnostic::writer_finalization_failed(format!(
                                "runtime sidecar line {} missing required field frame_id",
                                line_number + 1
                            ))
                        })?,
                        runtime_variable_id: event.runtime_variable_id.ok_or_else(|| {
                            RecorderDiagnostic::writer_finalization_failed(format!(
                                "runtime sidecar line {} missing required field runtime_variable_id",
                                line_number + 1
                            ))
                        })?,
                        slot: event.slot.ok_or_else(|| {
                            RecorderDiagnostic::writer_finalization_failed(format!(
                                "runtime sidecar line {} missing required field slot",
                                line_number + 1
                            ))
                        })?,
                        slot_template: require_optional_sidecar_string(
                            event.slot_template,
                            "slot_template",
                            line_number + 1,
                        )?,
                        name: require_optional_sidecar_string(
                            event.name,
                            "name",
                            line_number + 1,
                        )?,
                        value: event.value.unwrap_or(serde_json::Value::Null),
                    });
                }
                "drop_variables" => {
                    trace_events.push(RuntimeTraceEvent::DropVariables {
                        frame_id: event.frame_id.ok_or_else(|| {
                            RecorderDiagnostic::writer_finalization_failed(format!(
                                "runtime sidecar line {} missing required field frame_id",
                                line_number + 1
                            ))
                        })?,
                        variables: event.variables.unwrap_or_default(),
                    });
                }
                "exception_from" => {
                    trace_events.push(RuntimeTraceEvent::Exception {
                        module: require_sidecar_string(&event, "module", line_number + 1)?,
                        function: require_sidecar_string(&event, "function", line_number + 1)?,
                        arity: require_sidecar_u32(&event, "arity", line_number + 1)?,
                        class: event.class.unwrap_or_else(|| "error".to_string()),
                        reason: event.reason.unwrap_or(serde_json::Value::Null),
                        reason_repr: event.reason_repr.unwrap_or_default(),
                    });
                }
                "message_send" | "message_receive" => {
                    trace_events.push(RuntimeTraceEvent::Message {
                        payload: BeamMessagePayload {
                            schema: event
                                .schema
                                .unwrap_or_else(|| "codetracer.beam.message.v1".to_string()),
                            direction: require_optional_sidecar_string(
                                event.direction,
                                "direction",
                                line_number + 1,
                            )?,
                            trace_tag: require_optional_sidecar_string(
                                event.trace_tag,
                                "trace_tag",
                                line_number + 1,
                            )?,
                            tag: require_optional_sidecar_string(
                                event.tag,
                                "tag",
                                line_number + 1,
                            )?,
                            sender_pid: event.sender_pid,
                            sender_thread_id: event.sender_thread_id,
                            recipient_pid: event.recipient_pid,
                            recipient_thread_id: event.recipient_thread_id,
                            message_format: event
                                .message_format
                                .unwrap_or_else(|| "erlang_external_text".to_string()),
                            message_repr: require_optional_sidecar_string(
                                event.message_repr,
                                "message_repr",
                                line_number + 1,
                            )?,
                            message_truncated: event.message_truncated.unwrap_or(false),
                        },
                    });
                }
                "web_request_start" | "web_request_stop" => {
                    let span_id = event.span_id.ok_or_else(|| {
                        RecorderDiagnostic::writer_finalization_failed(format!(
                            "runtime sidecar line {} missing required field span_id",
                            line_number + 1
                        ))
                    })?;
                    let thread_id = event.thread_id.unwrap_or(root_thread_id);
                    let pid = event.pid.clone().unwrap_or_default();
                    let wall_ns = event.wall_ns.unwrap_or(0);
                    let metadata = event.metadata.clone().unwrap_or_default();
                    trace_events.push(if event.event == "web_request_start" {
                        RuntimeTraceEvent::WebRequestStart {
                            span_id,
                            thread_id,
                            pid,
                            wall_ns,
                            metadata,
                        }
                    } else {
                        let _ = (&pid, thread_id);
                        RuntimeTraceEvent::WebRequestStop {
                            span_id,
                            wall_ns,
                            metadata,
                        }
                    });
                }
                _ => {}
            }
        }

        if !(saw_start && saw_switch && saw_exit && delivered) {
            return Err(RecorderDiagnostic::writer_finalization_failed(format!(
                "runtime session did not deliver required lifecycle events: start={saw_start}, switch={saw_switch}, exit={saw_exit}, delivered={delivered}"
            )));
        }

        Ok(RuntimeDelivery {
            delivered,
            root_thread_id,
            root_pid,
            trace_events,
        })
    }
}

fn copy_standalone_metadata_artifacts(
    build: &StandaloneBuildSummary,
    out_dir: &Path,
) -> io::Result<()> {
    for artifact in &build.manifests {
        copy_trace_artifact(&build.build_dir, out_dir, &artifact.trace_copy_path)?;
    }
    for artifact in &build.source_maps {
        copy_trace_artifact(&build.build_dir, out_dir, &artifact.trace_copy_path)?;
    }
    for artifact in &build.transformed_form_dumps {
        copy_trace_artifact(&build.build_dir, out_dir, &artifact.trace_copy_path)?;
    }
    Ok(())
}

fn copy_trace_artifact(build_dir: &Path, out_dir: &Path, trace_copy_path: &str) -> io::Result<()> {
    let source = build_dir.join(trace_copy_path);
    if !source.is_file() {
        return Ok(());
    }
    let destination = out_dir.join(trace_copy_path);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(source, destination)?;
    Ok(())
}

fn require_optional_sidecar_string(
    value: Option<String>,
    field: &str,
    line_number: usize,
) -> Result<String, RecorderDiagnostic> {
    value.ok_or_else(|| {
        RecorderDiagnostic::writer_finalization_failed(format!(
            "runtime sidecar line {line_number} missing required field {field}"
        ))
    })
}

fn require_sidecar_string(
    event: &RuntimeSidecarEvent,
    field: &str,
    line_number: usize,
) -> Result<String, RecorderDiagnostic> {
    let value = match field {
        "module" => event.module.clone(),
        "function" => event.function.clone(),
        _ => None,
    };
    value.ok_or_else(|| {
        RecorderDiagnostic::writer_finalization_failed(format!(
            "runtime sidecar line {line_number} missing required field {field}"
        ))
    })
}

fn require_sidecar_u32(
    event: &RuntimeSidecarEvent,
    field: &str,
    line_number: usize,
) -> Result<u32, RecorderDiagnostic> {
    let value = match field {
        "arity" => event.arity,
        _ => None,
    };
    value.ok_or_else(|| {
        RecorderDiagnostic::writer_finalization_failed(format!(
            "runtime sidecar line {line_number} missing required field {field}"
        ))
    })
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct FunctionKey {
    module: String,
    function: String,
    arity: u32,
    kind: String,
    defining_path: PathBuf,
    defining_line: i64,
}

struct FunctionInterner {
    specs: HashMap<(String, String, u32), TraceFunctionSpec>,
    ids: HashMap<FunctionKey, FunctionId>,
}

impl FunctionInterner {
    fn new(functions: &[TraceFunctionSpec]) -> Self {
        let specs = functions
            .iter()
            .cloned()
            .map(|function| {
                (
                    (
                        function.module.clone(),
                        function.function.clone(),
                        function.arity,
                    ),
                    function,
                )
            })
            .collect();
        Self {
            specs,
            ids: HashMap::new(),
        }
    }

    fn ensure_id(
        &mut self,
        writer: &mut NimTraceWriter,
        module: &str,
        function: &str,
        arity: u32,
        source_root: &Path,
        runtime_location: Option<&ResolvedSourceLocation>,
    ) -> FunctionId {
        let spec = self
            .specs
            .get(&(module.to_string(), function.to_string(), arity))
            .cloned()
            .unwrap_or_else(|| TraceFunctionSpec {
                module: module.to_string(),
                function: function.to_string(),
                arity,
                kind: "beam".to_string(),
                source_path: source_root.join("<unknown>"),
                line: 1,
                manifest_id: "unknown".to_string(),
                function_key: format!("{module}.{function}/{arity}"),
                location_id: 0,
                clause_id: 0,
                resolved_source_path: runtime_location
                    .map(|location| normalize_build_path(Path::new(&location.build_path)))
                    .unwrap_or_else(|| source_root.join("<unknown>")),
                resolved_line: runtime_location.map(|location| location.line).unwrap_or(1),
                resolved_column: runtime_location.and_then(|location| location.column),
                resolution_strategy: runtime_location
                    .map(|location| location.resolution.clone())
                    .unwrap_or_else(|| "unknown_generated_fallback".to_string()),
                trace_copy_path: runtime_location
                    .map(|location| location.trace_copy_path.clone())
                    .unwrap_or_else(|| "generated/<unknown>".to_string()),
            });
        let key = FunctionKey {
            module: spec.module.clone(),
            function: spec.function.clone(),
            arity: spec.arity,
            kind: spec.kind.clone(),
            defining_path: spec.resolved_source_path.clone(),
            defining_line: spec.resolved_line,
        };
        if let Some(id) = self.ids.get(&key) {
            return *id;
        }

        let display_name = function_display_name(&spec);
        let id = writer.ensure_function_id(
            &display_name,
            &spec.resolved_source_path,
            Line(spec.resolved_line),
        );
        self.ids.insert(key, id);
        id
    }
}

fn function_display_name(function: &TraceFunctionSpec) -> String {
    let module = if function.kind == "elixir" {
        function
            .module
            .strip_prefix("Elixir.")
            .unwrap_or(&function.module)
            .to_string()
    } else {
        function.module.clone()
    };
    let separator = if function.kind == "erlang" { ":" } else { "." };
    format!(
        "{module}{separator}{name}/{arity}",
        name = function.function,
        arity = function.arity
    )
}

fn json_to_trace_value(writer: &mut NimTraceWriter, value: &serde_json::Value) -> ValueRecord {
    json_to_trace_value_with(value, &mut |kind, lang_type, _specific_info| {
        writer.ensure_type_id(kind, lang_type)
    })
    .unwrap_or_else(|error| {
        let type_id = writer.ensure_type_id(TypeKind::Error, "beam_encoder_error");
        ValueRecord::Error {
            msg: error,
            type_id,
        }
    })
}

fn json_to_trace_value_with<F>(
    value: &serde_json::Value,
    ensure_type: &mut F,
) -> Result<ValueRecord, String>
where
    F: FnMut(TypeKind, &str, TypeSpecificInfo) -> TypeId,
{
    let Some(object) = value.as_object() else {
        let type_id = ensure_type(TypeKind::Raw, "term", TypeSpecificInfo::None);
        return Ok(ValueRecord::Raw {
            r: value.to_string(),
            type_id,
        });
    };
    if object
        .get("ct_value_schema")
        .and_then(serde_json::Value::as_str)
        != Some("codetracer.beam.value.v1")
    {
        let type_id = ensure_type(TypeKind::Raw, "term", TypeSpecificInfo::None);
        return Ok(ValueRecord::Raw {
            r: value.to_string(),
            type_id,
        });
    }

    let kind = object
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "beam value missing kind".to_string())?;
    let lang_type = object
        .get("lang_type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("term");
    let type_kind = object
        .get("type_kind")
        .and_then(serde_json::Value::as_str)
        .and_then(type_kind_from_name)
        .unwrap_or(TypeKind::Raw);

    match kind {
        "int" => {
            let type_id = ensure_type(TypeKind::Int, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::Int {
                i: object
                    .get("value")
                    .and_then(serde_json::Value::as_i64)
                    .ok_or_else(|| "beam int missing i64 value".to_string())?,
                type_id,
            })
        }
        "bigint" => {
            let type_id = ensure_type(TypeKind::Int, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::BigInt {
                b: decode_hex(
                    object
                        .get("bytes_hex")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(""),
                )?,
                negative: object
                    .get("negative")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                type_id,
            })
        }
        "float" => {
            let type_id = ensure_type(TypeKind::Float, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::Float {
                f: object
                    .get("value")
                    .and_then(serde_json::Value::as_f64)
                    .ok_or_else(|| "beam float missing f64 value".to_string())?,
                type_id,
            })
        }
        "bool" => {
            let type_id = ensure_type(TypeKind::Bool, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::Bool {
                b: object
                    .get("value")
                    .and_then(serde_json::Value::as_bool)
                    .ok_or_else(|| "beam bool missing bool value".to_string())?,
                type_id,
            })
        }
        "none" => {
            let type_id = ensure_type(TypeKind::None, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::None { type_id })
        }
        "string" => {
            let type_id = ensure_type(TypeKind::String, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::String {
                text: object
                    .get("value")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                type_id,
            })
        }
        "list" => {
            let elements = object
                .get("elements")
                .and_then(serde_json::Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .map(|value| json_to_trace_value_with(value, ensure_type))
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?
                .unwrap_or_default();
            let type_id = ensure_type(TypeKind::Seq, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::Sequence {
                elements,
                is_slice: false,
                type_id,
            })
        }
        "tuple" => {
            let elements = object
                .get("elements")
                .and_then(serde_json::Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .map(|value| json_to_trace_value_with(value, ensure_type))
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?
                .unwrap_or_default();
            let type_id = ensure_type(TypeKind::Tuple, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::Tuple { elements, type_id })
        }
        "map_struct" | "record" => {
            let mut field_values = Vec::new();
            let mut field_types = Vec::new();
            for field in object
                .get("fields")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
            {
                let name = field
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<field>")
                    .to_string();
                let value = json_to_trace_value_with(
                    field
                        .get("value")
                        .ok_or_else(|| "beam struct field missing value".to_string())?,
                    ensure_type,
                )?;
                field_types.push(FieldTypeRecord {
                    name,
                    type_id: value_type_id(&value).unwrap_or(TypeId(0)),
                });
                field_values.push(value);
            }
            let type_id = ensure_type(
                TypeKind::Struct,
                lang_type,
                TypeSpecificInfo::Struct {
                    fields: field_types,
                },
            );
            Ok(ValueRecord::Struct {
                field_values,
                type_id,
            })
        }
        "truncated" => {
            let type_id = ensure_type(TypeKind::NonExpanded, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::Raw {
                r: object
                    .get("value")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("[truncated]")
                    .to_string(),
                type_id,
            })
        }
        "raw" | "atom" => {
            let type_id = ensure_type(type_kind, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::Raw {
                r: object
                    .get("value")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                type_id,
            })
        }
        other => {
            let type_id = ensure_type(TypeKind::Raw, lang_type, TypeSpecificInfo::None);
            Ok(ValueRecord::Raw {
                r: format!("[unsupported beam value kind {other}]"),
                type_id,
            })
        }
    }
}

fn value_type_id(value: &ValueRecord) -> Option<TypeId> {
    match value {
        ValueRecord::Int { type_id, .. }
        | ValueRecord::Float { type_id, .. }
        | ValueRecord::Bool { type_id, .. }
        | ValueRecord::String { type_id, .. }
        | ValueRecord::Sequence { type_id, .. }
        | ValueRecord::Tuple { type_id, .. }
        | ValueRecord::Struct { type_id, .. }
        | ValueRecord::Variant { type_id, .. }
        | ValueRecord::Reference { type_id, .. }
        | ValueRecord::Raw { type_id, .. }
        | ValueRecord::Error { type_id, .. }
        | ValueRecord::None { type_id }
        | ValueRecord::BigInt { type_id, .. }
        | ValueRecord::Char { type_id, .. } => Some(*type_id),
        ValueRecord::Cell { .. } => None,
    }
}

fn type_kind_from_name(name: &str) -> Option<TypeKind> {
    match name {
        "Seq" => Some(TypeKind::Seq),
        "Set" => Some(TypeKind::Set),
        "Array" => Some(TypeKind::Array),
        "Struct" => Some(TypeKind::Struct),
        "Int" => Some(TypeKind::Int),
        "Float" => Some(TypeKind::Float),
        "String" => Some(TypeKind::String),
        "Char" => Some(TypeKind::Char),
        "Bool" => Some(TypeKind::Bool),
        "Ref" => Some(TypeKind::Ref),
        "Raw" => Some(TypeKind::Raw),
        "TableKind" => Some(TypeKind::TableKind),
        "FunctionKind" => Some(TypeKind::FunctionKind),
        "Tuple" => Some(TypeKind::Tuple),
        "None" => Some(TypeKind::None),
        "NonExpanded" => Some(TypeKind::NonExpanded),
        "Error" => Some(TypeKind::Error),
        "Any" => Some(TypeKind::Any),
        _ => None,
    }
}

fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err("hex string has odd length".to_string());
    }
    (0..text.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&text[index..index + 2], 16)
                .map_err(|error| format!("invalid hex byte: {error}"))
        })
        .collect()
}

/// The launch targets this recorder knows how to instrument and inject into.
///
/// Three of them are BUILD TOOLS (`mix`, `rebar3`) or the raw emulator
/// (`erl`); the other two are the SCRIPT RUNNERS the CodeTracer desktop core
/// dispatches for a single-file recording — `codetracer/src/ct/trace/
/// recorder_dispatch.nim` builds `… -- elixir <program>` for `LangElixir`
/// (`.ex`/`.exs`) and `… -- escript <program>` for `LangErlang`
/// (`.erl`/`.hrl`).
///
/// Anything not in this table is treated as a non-BEAM command and run
/// verbatim without instrumentation.  Adding a name here without also adding
/// a `prepare_*_target` arm is a hard error at record time, never a silent
/// pass-through — see `RuntimeSession::prepare_target`.
const BEAM_TARGET_COMMANDS: [&str; 5] = ["mix", "erl", "rebar3", "elixir", "escript"];

fn is_beam_target(target_command: &str) -> bool {
    BEAM_TARGET_COMMANDS.contains(&target_program_name(target_command).as_str())
}

/// Pick the BEAM source language to record in `trace_meta.json` based on the
/// target launcher. Mix-driven and `elixir`-driven runs are Elixir-first;
/// plain `erl`, rebar3 and `escript` runs are Erlang-first (the core only
/// reaches `escript` for `.erl`/`.hrl` programs). Non-BEAM and unknown
/// targets keep the legacy "elixir" default for backward compatibility with
/// M2/M3 fixtures.
fn detect_target_language(target_command: &str) -> &'static str {
    match target_program_name(target_command).as_str() {
        "erl" | "rebar3" | "escript" => "erlang",
        _ => "elixir",
    }
}

/// Which BEAM compiler builds the CodeTracer runtime app (and, for Elixir,
/// the user's modules) for a given launch target.
///
/// This is not cosmetic. A dev shell can pin `elixir` against one OTP
/// release and `erl`/`erlc`/`escript` against another (this repo's shell
/// pins Elixir 1.18 on OTP 27 and Erlang 28); a BEAM file emitted by the
/// newer `erlc` cannot be loaded by the older emulator. Compiling the
/// runtime with the same toolchain that will RUN it keeps the two ends on
/// one OTP release.
fn runtime_compiler_for_target(target_command: &str) -> RuntimeCompiler {
    match target_program_name(target_command).as_str() {
        "mix" | "elixir" => RuntimeCompiler::Elixir,
        _ => RuntimeCompiler::Erlc,
    }
}

#[derive(Clone, Copy)]
enum RuntimeCompiler {
    Erlc,
    Elixir,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StandaloneBuildSummary {
    schema: String,
    build_dir: PathBuf,
    source_root: PathBuf,
    source_paths: Vec<PathBuf>,
    instrumented_ebin: PathBuf,
    manifests: Vec<ManifestArtifact>,
    source_maps: Vec<SourceMapArtifact>,
    transformed_form_dumps: Vec<TransformedFormsDump>,
    trace_functions: Vec<TraceFunctionSpec>,
    step_locations: Vec<TraceLocationSpec>,
    /// One record per standalone `.ex`/`.exs` source compiled outside a Mix
    /// project: which modules it defined, and where the generated entry
    /// script holding its TOP-LEVEL expressions was written.
    ///
    /// `prepare_elixir_target` runs that entry script — not the original
    /// file — so the instrumented modules on the code path are the ones the
    /// program calls. Empty for Mix builds and for Erlang-only builds.
    #[serde(default)]
    elixir_entries: Vec<ElixirEntry>,
}

/// The `elixir` launch target's ahead-of-time split of one `.ex`/`.exs`
/// program: `modules` were compiled and instrumented into the build's
/// instrumented ebin, `entry_path` holds everything else.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct ElixirEntry {
    #[serde(default)]
    schema: String,
    source_path: PathBuf,
    entry_path: PathBuf,
    #[serde(default)]
    expression: String,
    #[serde(default)]
    modules: Vec<String>,
}

fn is_elixir_source(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("ex" | "exs")
    )
}

fn is_erlang_source(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("erl")
}

#[derive(Clone, Debug)]
struct ModuleSelection {
    include_modules: Vec<String>,
    exclude_modules: Vec<String>,
}

fn prepare_standalone_build(
    options: &BuildOptions,
) -> Result<StandaloneBuildSummary, RecorderDiagnostic> {
    let source_root = env::current_dir().map_err(|error| {
        RecorderDiagnostic::compile_failed(format!("failed to read current directory: {error}"))
    })?;
    let source_paths = discover_build_source_paths(&options.source_dirs)
        .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;
    let source_maps =
        discover_and_load_source_maps(&source_root, &options.source_maps).map_err(|error| {
            RecorderDiagnostic::source_map_failed(format!(
                "source-map discovery failed under {}: {error}",
                source_root.display()
            ))
        })?;
    let selection = ModuleSelection {
        include_modules: options.include_modules.clone(),
        exclude_modules: options.exclude_modules.clone(),
    };
    let filtered_source_paths = filter_source_paths_for_modules(&source_paths, &selection)
        .map_err(|error| match error {
            BuildFilterError::Io(error) => RecorderDiagnostic::compile_failed(error.to_string()),
            BuildFilterError::Mismatch(message) => {
                RecorderDiagnostic::module_filter_mismatch(message)
            }
        })?;

    // WHICH `.ex` FILES THIS BUILD COMPILES, and why it is not "all of them".
    //
    // `--source-dir` means different things per launch target, and only the
    // `elixir` target makes the recorder responsible for compiling Elixir:
    //
    //   * `mix`    — Mix compiles the project; `mix compile.codetracer`
    //                instruments it. The recorder must not compile it again.
    //   * `rebar3` — an Erlang project. A `.ex` under `--source-dir` there is
    //                a source-map ORIGINAL (see
    //                test-programs/erlang/rebar3_app/lib/original_generated.ex),
    //                never a compilation unit.
    //   * `erl` / `escript` — Erlang programs.
    //   * `elixir` — the single-file Elixir program IS the compilation unit,
    //                and nothing else will compile it. This is the case
    //                `run_standalone_elixir_build` exists for.
    //
    // The standalone `compile`/`instrument` subcommands carry no target and
    // keep the pre-existing behaviour: `.ex` files contribute trace functions
    // through source scanning, not through compilation.
    let compiles_elixir = options
        .target_command
        .as_deref()
        .map(|command| target_program_name(command) == "elixir")
        .unwrap_or(false);
    let elixir_sources = if compiles_elixir {
        filtered_source_paths
            .iter()
            .filter(|path| is_elixir_source(path))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let erlang_sources = filtered_source_paths
        .iter()
        .filter(|path| is_erlang_source(path))
        .cloned()
        .collect::<Vec<_>>();
    // Everything the Elixir half does NOT own. Identical to the full
    // discovered set for every target but `elixir`, which is what keeps the
    // other four targets on exactly the path they were on before.
    let non_elixir_sources = filtered_source_paths
        .iter()
        .filter(|path| !compiles_elixir || !is_elixir_source(path))
        .cloned()
        .collect::<Vec<_>>();

    // The runtime app has to be compiled by the toolchain that will LOAD it.
    // With a launch target we know which one that is; the standalone
    // `compile`/`instrument` subcommands have always used `erlc`.
    let runtime_compiler = match options.target_command.as_deref() {
        Some(target_command) => runtime_compiler_for_target(target_command),
        None => RuntimeCompiler::Erlc,
    };
    let runtime_ebin = compile_runtime_app_with(&options.build_dir, runtime_compiler)
        .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;

    // Elixir half. Compiled by the Elixir compiler itself (there is no Mix
    // project to host `mix compile.codetracer`), then instrumented through
    // the same `codetracer_forms` abstract-forms transform the Erlang half
    // uses — see docs/launch-targets.md.
    let elixir_build = if elixir_sources.is_empty() {
        None
    } else {
        Some(run_standalone_elixir_build(
            options,
            &source_root,
            &elixir_sources,
            &runtime_ebin,
        )?)
    };

    // Erlang half, unchanged: `.erl` sources go straight to
    // `codetracer_forms:instrument_file/4`.
    let instrumentation = instrument_erlang_sources(
        &options.build_dir,
        &source_root,
        &non_elixir_sources,
        &runtime_ebin,
        &source_maps,
        Some(&selection),
    )
    .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;
    let erlang_trace_functions =
        discover_trace_functions(&source_root, &non_elixir_sources, &source_maps)
            .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;
    let (mut manifests, mut source_map_artifacts) = write_recorder_metadata(
        &options.build_dir,
        &source_root,
        &erlang_trace_functions,
        &instrumentation.locations,
        &instrumentation.variable_slot_templates,
        &source_maps,
        &instrumentation.dumps,
    )
    .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;

    let mut trace_functions = erlang_trace_functions;
    let mut step_locations = instrumentation.locations;
    let mut transformed_form_dumps = instrumentation.dumps;
    let mut instrumented_ebin = instrumentation.ebin_dir;
    let mut elixir_entries = Vec::new();

    if let Some(build) = elixir_build {
        instrumented_ebin = Some(build.instrumented_ebin.clone());
        manifests.extend(build.manifests);
        source_map_artifacts.extend(build.source_maps);
        transformed_form_dumps.extend(build.transformed_form_dumps);
        trace_functions.extend(build.trace_functions);
        step_locations.extend(build.step_locations);
        elixir_entries = build.elixir_entries;
    }

    // THE GUARD. Reaching here with nothing instrumented means the recorder
    // would go on to produce a trace describing none of the program — the
    // silent-incompleteness pattern codetracer-specs/CLI/ct/record.md forbids.
    // Fail, and name what was looked at.
    let instrumented_ebin = instrumented_ebin.ok_or_else(|| {
        RecorderDiagnostic::compile_failed(format!(
            "no BEAM sources were compiled into an instrumented ebin: \
             {source_count} discovered source(s) under {source_dirs} \
             ({erlang_count} Erlang, {elixir_count} compilable Elixir) yielded nothing \
             to instrument",
            source_count = filtered_source_paths.len(),
            source_dirs = options
                .source_dirs
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            erlang_count = erlang_sources.len(),
            elixir_count = elixir_sources.len(),
        ))
    })?;
    if trace_functions.is_empty() {
        return Err(RecorderDiagnostic::compile_failed(format!(
            "instrumented ebin {} contains no traceable functions: the recording would be empty",
            instrumented_ebin.display()
        )));
    }

    Ok(StandaloneBuildSummary {
        schema: "codetracer.beam.standalone-build.v1".to_string(),
        build_dir: options.build_dir.clone(),
        source_root,
        source_paths: filtered_source_paths,
        instrumented_ebin,
        manifests,
        source_maps: source_map_artifacts,
        transformed_form_dumps,
        trace_functions,
        step_locations,
        elixir_entries,
    })
}

/// JSON handed to `scripts/standalone-elixir-build.exs`.
#[derive(Serialize)]
struct StandaloneElixirBuildSpec<'a> {
    schema: &'static str,
    build_dir: &'a Path,
    source_root: &'a Path,
    sources: &'a [PathBuf],
    runtime_ebin: &'a Path,
    summary_path: &'a Path,
    include_modules: &'a [String],
    exclude_modules: &'a [String],
}

/// Compile and instrument loose `.ex`/`.exs` sources with no Mix project in
/// sight.
///
/// The work happens inside `elixir` rather than here because only the Elixir
/// compiler can parse Elixir, and because the instrumented modules must be
/// emitted by the same OTP release that will load them. The Rust side owns
/// the build directory layout and merges the result; see
/// docs/launch-targets.md for why the alternatives (a throwaway Mix project,
/// or `elixirc` over the whole file) were rejected.
fn run_standalone_elixir_build(
    options: &BuildOptions,
    source_root: &Path,
    elixir_sources: &[PathBuf],
    runtime_ebin: &Path,
) -> Result<StandaloneBuildSummary, RecorderDiagnostic> {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = repo_root.join("scripts/standalone-elixir-build.exs");
    if !script.is_file() {
        return Err(RecorderDiagnostic::compile_failed(format!(
            "standalone Elixir build driver is missing at {}",
            script.display()
        )));
    }

    let spec_path = options.build_dir.join("standalone_elixir_spec.json");
    let summary_path = options.build_dir.join("standalone_elixir_build.json");
    fs::create_dir_all(&options.build_dir)
        .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;
    let spec = StandaloneElixirBuildSpec {
        schema: "codetracer.beam.standalone-elixir-spec.v1",
        build_dir: &options.build_dir,
        source_root,
        sources: elixir_sources,
        runtime_ebin,
        summary_path: &summary_path,
        include_modules: &options.include_modules,
        exclude_modules: &options.exclude_modules,
    };
    let spec_json = serde_json::to_vec_pretty(&spec)
        .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;
    fs::write(&spec_path, spec_json)
        .map_err(|error| RecorderDiagnostic::compile_failed(error.to_string()))?;

    let output = run_beam_tool(
        "elixir",
        &[
            "-pa",
            &runtime_ebin.display().to_string(),
            &script.display().to_string(),
            &spec_path.display().to_string(),
        ],
    )
    .map_err(|error| {
        RecorderDiagnostic::compile_failed(format!(
            "failed to run the standalone Elixir build driver ({}): {error}",
            script.display()
        ))
    })?;
    if !output.status.success() {
        return Err(RecorderDiagnostic::compile_failed(format!(
            "standalone Elixir build failed with status {:?} for {}\n{}{}",
            output.status.code(),
            elixir_sources
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    let text = fs::read_to_string(&summary_path).map_err(|error| {
        RecorderDiagnostic::compile_failed(format!(
            "standalone Elixir build reported success but wrote no summary at {}: {error}",
            summary_path.display()
        ))
    })?;
    let mut summary: StandaloneBuildSummary = serde_json::from_str(&text).map_err(|error| {
        RecorderDiagnostic::compile_failed(format!(
            "unreadable standalone Elixir build summary at {}: {error}",
            summary_path.display()
        ))
    })?;
    if summary.schema != "codetracer.beam.standalone-build.v1" {
        return Err(RecorderDiagnostic::compile_failed(format!(
            "unsupported standalone Elixir build schema {} in {}",
            summary.schema,
            summary_path.display()
        )));
    }
    for path in &mut summary.source_paths {
        *path = normalize_build_path(path);
    }
    Ok(summary)
}

fn write_standalone_build_summary(
    build_dir: &Path,
    _subcommand: &str,
    build: &StandaloneBuildSummary,
) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(build_dir)?;
    fs::write(
        build_dir.join("standalone_build.json"),
        serde_json::to_vec_pretty(build)?,
    )?;
    Ok(())
}

fn read_standalone_build_summary(
    build_dir: &Path,
) -> Result<StandaloneBuildSummary, RecorderDiagnostic> {
    let path = build_dir.join("standalone_build.json");
    let text = fs::read_to_string(&path).map_err(|error| {
        RecorderDiagnostic::compile_failed(format!(
            "missing standalone build manifest {}: {error}",
            path.display()
        ))
    })?;
    let mut build: StandaloneBuildSummary = serde_json::from_str(&text).map_err(|error| {
        RecorderDiagnostic::compile_failed(format!(
            "invalid standalone build manifest {}: {error}",
            path.display()
        ))
    })?;
    if build.schema != "codetracer.beam.standalone-build.v1" {
        return Err(RecorderDiagnostic::compile_failed(format!(
            "unsupported standalone build schema {} in {}",
            build.schema,
            path.display()
        )));
    }
    for manifest in &mut build.manifests {
        if manifest.runtime_path.is_empty() {
            manifest.runtime_path = build
                .build_dir
                .join(&manifest.trace_copy_path)
                .display()
                .to_string();
        }
    }
    for dump in &mut build.transformed_form_dumps {
        if dump.runtime_path.is_empty() {
            dump.runtime_path = build
                .build_dir
                .join(&dump.trace_copy_path)
                .display()
                .to_string();
        }
    }

    // Re-root every recorded source path through `normalize_build_path`.
    // The Elixir-side `build_mix_project` emits paths in the BEAM
    // `filename` convention (lowercase drive, forward slashes — `d:/...`),
    // while Rust source discovery yields the OS-native `D:\...`. Without
    // this, a step recorded against `d:/.../foo.ex` and a breakpoint
    // resolved against `D:\...\foo.ex` land on two different PathIds in
    // the trace and never match — breakpoints silently never fire on
    // Windows. Canonicalizing both to the same spelling fixes this.
    for spec in &mut build.step_locations {
        spec.resolved_source_path = normalize_build_path(&spec.resolved_source_path);
    }
    for func in &mut build.trace_functions {
        func.resolved_source_path = normalize_build_path(&func.resolved_source_path);
    }
    for path in &mut build.source_paths {
        *path = normalize_build_path(path);
    }

    Ok(build)
}

fn compile_runtime_app(out_dir: &Path, target_command: &str) -> Result<PathBuf, Box<dyn Error>> {
    compile_runtime_app_with(out_dir, runtime_compiler_for_target(target_command))
}

fn compile_runtime_app_with(
    out_dir: &Path,
    compiler: RuntimeCompiler,
) -> Result<PathBuf, Box<dyn Error>> {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src_dir = repo_root.join("apps/codetracer_erlang_runtime/src");
    let build_dir = out_dir.join("runtime").join(RUNTIME_APP_NAME);
    let ebin_dir = build_dir.join("ebin");
    fs::create_dir_all(&ebin_dir).map_err(at_path(&ebin_dir))?;

    for module in [
        "codetracer_erlang_runtime.erl",
        "codetracer_session.erl",
        "codetracer_forms.erl",
        "codetracer_value_encoder.erl",
        "codetracer_native_tracer.erl",
    ] {
        let source = src_dir.join(module);
        let output = compile_erlang_runtime_source(&source, &ebin_dir, compiler)?;
        if !output.status.success() {
            return Err(format!(
                "runtime compile {} failed with status {:?}\n{}{}",
                source.display(),
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
    }

    let app_src = src_dir.join(format!("{RUNTIME_APP_NAME}.app.src"));
    fs::copy(&app_src, ebin_dir.join(format!("{RUNTIME_APP_NAME}.app")))
        .map_err(at_path(&app_src))?;
    Ok(ebin_dir)
}

/// Run a BEAM tool (`erlc`, `elixir`, `erl`, …) to completion, capturing
/// its output.
///
/// Resolves Windows `.bat`/`.cmd` launchers via `resolve_target_command`
/// (the OS launcher behind `Command::new` only appends `.exe`), and
/// routes a resolved batch launcher through `cmd /c` with a hand-built,
/// cmd-quoted command line so the `-e <elixir expr>` payload survives
/// Rust >= 1.77's batch-argument validator *and* cmd's re-tokenization.
fn run_beam_tool(program: &str, args: &[&str]) -> io::Result<std::process::Output> {
    let resolved = resolve_target_command(program);

    #[cfg(windows)]
    if let Some(path) = resolved.as_deref() {
        if is_windows_batch(path) {
            use std::os::windows::process::CommandExt;
            let mut line = String::from("/c \"");
            line.push_str(&cmd_quote(&path.display().to_string()));
            for arg in args {
                line.push(' ');
                line.push_str(&cmd_quote(arg));
            }
            line.push('"');
            return Command::new("cmd").raw_arg(&line).output();
        }
    }

    let program_os: &std::ffi::OsStr = resolved
        .as_deref()
        .map(|p| p.as_os_str())
        .unwrap_or_else(|| program.as_ref());
    Command::new(program_os)
        .args(args)
        .output()
        .map_err(|error| spawn_error(program, resolved.as_deref(), error))
}

/// A BEAM tool that could not be started, named. The OS error alone ("No such
/// file or directory") says neither which program was missing nor where it was
/// looked up, which leaves a failed recording untraceable. The error kind is
/// kept so callers that branch on it still can.
fn spawn_error(program: &str, resolved: Option<&Path>, error: io::Error) -> io::Error {
    let looked_up = match resolved {
        Some(path) => format!("resolved to {}", path.display()),
        None => format!(
            "not found on PATH={}",
            env::var("PATH").unwrap_or_else(|_| "<unset>".to_string())
        ),
    };
    io::Error::new(
        error.kind(),
        format!("failed to run `{program}` ({looked_up}): {error}"),
    )
}

/// Attach the path an I/O step was operating on to its error, keeping the kind.
fn at_path(path: &Path) -> impl FnOnce(io::Error) -> io::Error + '_ {
    move |error| io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn compile_erlang_runtime_source(
    source: &Path,
    ebin_dir: &Path,
    compiler: RuntimeCompiler,
) -> io::Result<std::process::Output> {
    match compiler {
        RuntimeCompiler::Erlc => run_beam_tool(
            "erlc",
            &[
                "+debug_info",
                "-o",
                &ebin_dir.display().to_string(),
                &source.display().to_string(),
            ],
        ),
        RuntimeCompiler::Elixir => {
            let expr = format!(
                "case :compile.file({source}, [:debug_info, {{:outdir, {outdir}}}]) do {{:ok, _}} -> :ok; other -> raise inspect(other) end",
                source = elixir_charlist(&source.display().to_string()),
                outdir = elixir_charlist(&ebin_dir.display().to_string())
            );
            run_beam_tool("elixir", &["-e", &expr])
        }
    }
}

/// Names of build-system manifest files discovered alongside real BEAM
/// sources. They belong in the trace path table (the GUI can open them)
/// but must never be chosen as the trace's `start()` anchor — see
/// [`RecordingSession::select_start_anchor`].
const BUILD_MANIFEST_FILENAMES: [&str; 3] = ["mix.exs", "rebar.config", "Makefile"];

/// Returns `true` if `path`'s file name is a known build-system manifest
/// (`mix.exs`, `rebar.config`, `Makefile`) rather than a program source.
fn is_build_manifest(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            BUILD_MANIFEST_FILENAMES
                .iter()
                .any(|manifest| name.eq_ignore_ascii_case(manifest))
        })
        .unwrap_or(false)
}

fn discover_source_paths(source_root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for dirname in ["lib", "src", "test"] {
        let dir = source_root.join(dirname);
        if dir.is_dir() {
            collect_source_paths(&dir, &mut paths)?;
        }
    }
    for filename in BUILD_MANIFEST_FILENAMES {
        let file = source_root.join(filename);
        if file.is_file() {
            paths.push(file);
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn collect_source_paths(dir: &Path, paths: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_source_paths(&path, paths)?;
        } else if is_source_file(&path) {
            paths.push(path);
        }
    }
    Ok(())
}

fn discover_build_source_paths(inputs: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for input in inputs {
        let path = normalize_build_path(input);
        if path.is_dir() {
            collect_source_paths(&path, &mut paths)?;
        } else if path.is_file() && is_source_file(&path) {
            paths.push(path);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "source input does not exist or is not a BEAM source: {}",
                    path.display()
                ),
            ));
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn discover_source_maps(source_root: &Path) -> io::Result<Vec<SparseSourceMap>> {
    let mut paths = Vec::new();
    for dirname in ["source_maps", "codetracer_source_maps"] {
        let dir = source_root.join(dirname);
        if dir.is_dir() {
            collect_json_paths(&dir, &mut paths)?;
        }
    }

    load_source_maps(source_root, paths)
}

fn discover_and_load_source_maps(
    source_root: &Path,
    explicit_paths: &[PathBuf],
) -> io::Result<Vec<SparseSourceMap>> {
    let mut paths = Vec::new();
    for dirname in ["source_maps", "codetracer_source_maps"] {
        let dir = source_root.join(dirname);
        if dir.is_dir() {
            collect_json_paths(&dir, &mut paths)?;
        }
    }
    for input in explicit_paths {
        let path = normalize_build_path(input);
        if path.is_dir() {
            collect_json_paths(&path, &mut paths)?;
        } else if path.is_file() {
            paths.push(path);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("source map path does not exist: {}", path.display()),
            ));
        }
    }
    paths.sort();
    paths.dedup();
    load_source_maps(source_root, paths)
}

fn load_source_maps(source_root: &Path, paths: Vec<PathBuf>) -> io::Result<Vec<SparseSourceMap>> {
    let mut source_maps = Vec::new();
    for path in paths {
        let text = fs::read_to_string(&path)?;
        let mut map: SparseSourceMap = serde_json::from_str(&text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid source map {}: {error}", path.display()),
            )
        })?;
        if map.schema != "codetracer.beam.sourcemap.v1" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported source map schema {} in {}",
                    map.schema,
                    path.display()
                ),
            ));
        }
        map.generated_path =
            normalize_build_path(&resolve_mapped_path(source_root, &map.generated_path))
                .display()
                .to_string();
        map.original_path =
            normalize_build_path(&resolve_mapped_path(source_root, &map.original_path))
                .display()
                .to_string();
        source_maps.push(map);
    }
    source_maps.sort_by(|left, right| {
        (&left.generated_path, &left.original_path)
            .cmp(&(&right.generated_path, &right.original_path))
    });
    Ok(source_maps)
}

fn collect_json_paths(dir: &Path, paths: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_json_paths(&path, paths)?;
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("json") {
            paths.push(path);
        }
    }
    Ok(())
}

enum BuildFilterError {
    Io(io::Error),
    Mismatch(String),
}

fn filter_source_paths_for_modules(
    source_paths: &[PathBuf],
    selection: &ModuleSelection,
) -> Result<Vec<PathBuf>, BuildFilterError> {
    let has_filters =
        !selection.include_modules.is_empty() || !selection.exclude_modules.is_empty();
    if !has_filters {
        return Ok(source_paths.to_vec());
    }

    let mut selected = Vec::new();
    let mut discovered_modules = Vec::new();
    for path in source_paths {
        if path.extension().and_then(|extension| extension.to_str()) != Some("erl") {
            selected.push(path.clone());
            continue;
        }
        let module = erlang_module_name(path).map_err(BuildFilterError::Io)?;
        discovered_modules.push(module.clone());
        if module_selected(&module, selection) {
            selected.push(path.clone());
        }
    }

    let selected_erlang = selected
        .iter()
        .any(|path| path.extension().and_then(|extension| extension.to_str()) == Some("erl"));
    if !selected_erlang {
        return Err(BuildFilterError::Mismatch(format!(
            "include={:?} exclude={:?} discovered={:?}",
            selection.include_modules, selection.exclude_modules, discovered_modules
        )));
    }
    Ok(selected)
}

fn erlang_module_name(path: &Path) -> io::Result<String> {
    let text = fs::read_to_string(path)?;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("-module(") {
            if let Some((name, _)) = rest.split_once(')') {
                return Ok(name.trim().trim_matches('\'').to_string());
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("missing -module attribute in {}", path.display()),
    ))
}

fn module_selected(module: &str, selection: &ModuleSelection) -> bool {
    let included = selection.include_modules.is_empty()
        || selection
            .include_modules
            .iter()
            .any(|pattern| wildcard_match(pattern, module));
    let excluded = selection
        .exclude_modules
        .iter()
        .any(|pattern| wildcard_match(pattern, module));
    included && !excluded
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    wildcard_match_bytes(pattern.as_bytes(), value.as_bytes())
}

fn wildcard_match_bytes(pattern: &[u8], value: &[u8]) -> bool {
    match (pattern.split_first(), value.split_first()) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some((&b'*', rest)), _) => {
            wildcard_match_bytes(rest, value)
                || value
                    .split_first()
                    .is_some_and(|(_, tail)| wildcard_match_bytes(pattern, tail))
        }
        (Some((&b'?', rest)), Some((_, tail))) => wildcard_match_bytes(rest, tail),
        (Some((&left, rest)), Some((&right, tail))) if left == right => {
            wildcard_match_bytes(rest, tail)
        }
        _ => false,
    }
}

fn instrument_erlang_sources(
    out_dir: &Path,
    source_root: &Path,
    source_paths: &[PathBuf],
    runtime_ebin: &Path,
    source_maps: &[SparseSourceMap],
    _selection: Option<&ModuleSelection>,
) -> Result<InstrumentationArtifacts, Box<dyn Error>> {
    let erlang_sources = source_paths
        .iter()
        .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("erl"))
        .collect::<Vec<_>>();
    if erlang_sources.is_empty() {
        return Ok(InstrumentationArtifacts {
            ebin_dir: None,
            locations: Vec::new(),
            variable_slot_templates: Vec::new(),
            dumps: Vec::new(),
        });
    }

    let instrumented_root = out_dir.join("instrumented");
    let ebin_dir = instrumented_root.join("ebin");
    let locations_root = out_dir.join("recorder_metadata").join("step_locations");
    let dumps_root = out_dir.join("recorder_metadata").join("transformed_forms");
    fs::create_dir_all(&ebin_dir)?;
    fs::create_dir_all(&locations_root)?;
    fs::create_dir_all(&dumps_root)?;

    let mut locations = Vec::new();
    let mut variable_slot_templates = Vec::new();
    let mut dumps = Vec::new();

    for source_path in erlang_sources {
        let source_path = normalize_build_path(source_path);
        let relative = project_relative_path(source_root, &source_path);
        let safe = safe_filename(&relative.replace(['/', '\\'], "_"));
        let locations_path = locations_root.join(format!("{safe}.step-locations.json"));
        let dump_path = dumps_root.join(format!("{safe}.transformed.erl"));
        run_forms_instrumenter(
            runtime_ebin,
            &source_path,
            &ebin_dir,
            &locations_path,
            &dump_path,
        )?;

        let text = fs::read_to_string(&locations_path)?;
        let parsed: StepLocationsFile = serde_json::from_str(&text)?;
        if parsed.schema != "codetracer.beam.step-locations.v1" {
            return Err(format!(
                "unsupported step location schema {} in {}",
                parsed.schema,
                locations_path.display()
            )
            .into());
        }
        let parsed_source = normalize_build_path(Path::new(&parsed.source_path));
        if parsed_source != source_path {
            return Err(format!(
                "instrumenter reported source {} for {}",
                parsed.source_path,
                source_path.display()
            )
            .into());
        }

        variable_slot_templates.extend(parsed.variable_slot_templates.into_iter().map(|slot| {
            ManifestVariableSlotTemplate {
                function_key: slot.function_key,
                slot: slot.slot,
                name: slot.name,
                source: slot.source,
            }
        }));

        for raw in parsed.locations {
            let raw_source = normalize_build_path(Path::new(&raw.source_path));
            let resolved = resolve_source_location(
                source_root,
                source_maps,
                &raw_source,
                raw.line,
                raw.column,
            );
            locations.push(TraceLocationSpec {
                module: parsed.module.clone(),
                source_path: raw_source,
                location_id: raw.id,
                // Normalize through `normalize_build_path` so the path a
                // step is recorded against matches the canonical spelling
                // used for the discovered source-file list. The Elixir
                // source map emits paths with a lowercase drive letter and
                // forward slashes (`d:/...`), while source discovery yields
                // the OS-native `D:\...`; leaving them unequal made the
                // trace carry two PathIds for one file, so a breakpoint
                // resolved to one PathId never matched steps on the other.
                resolved_source_path: normalize_build_path(Path::new(&resolved.build_path)),
                resolved_line: resolved.line,
                resolved_column: resolved.column,
                resolution_strategy: resolved.resolution,
                trace_copy_path: resolved.trace_copy_path,
                generated: raw.generated,
            });
        }

        dumps.push(TransformedFormsDump {
            module: parsed.module,
            format: "erl_pp:form/1 pretty-printed Erlang source".to_string(),
            build_path: dump_path.display().to_string(),
            trace_copy_path: format!(
                "recorder_metadata/transformed_forms/{}",
                dump_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("transformed.erl")
            ),
            runtime_path: dump_path.display().to_string(),
        });
    }

    locations.sort_by(|left, right| {
        (
            &left.module,
            &left.source_path,
            left.resolved_line,
            left.resolved_column,
            left.location_id,
        )
            .cmp(&(
                &right.module,
                &right.source_path,
                right.resolved_line,
                right.resolved_column,
                right.location_id,
            ))
    });
    locations.dedup_by_key(|location| location.location_id);
    variable_slot_templates.sort_by(|left, right| {
        (&left.function_key, left.slot, &left.name).cmp(&(
            &right.function_key,
            right.slot,
            &right.name,
        ))
    });
    variable_slot_templates
        .dedup_by(|left, right| left.function_key == right.function_key && left.slot == right.slot);

    Ok(InstrumentationArtifacts {
        ebin_dir: Some(ebin_dir),
        locations,
        variable_slot_templates,
        dumps,
    })
}

fn run_forms_instrumenter(
    runtime_ebin: &Path,
    source_path: &Path,
    ebin_dir: &Path,
    locations_path: &Path,
    dump_path: &Path,
) -> Result<(), Box<dyn Error>> {
    let expression = format!(
        "case codetracer_forms:instrument_file({source}, {out_dir}, {locations}, {dump}) of ok -> halt(0); {{error, Reason}} -> io:format(standard_error, \"~tp~n\", [Reason]), halt(1) end.",
        source = erlang_string(&source_path.display().to_string()),
        out_dir = erlang_string(&ebin_dir.display().to_string()),
        locations = erlang_string(&locations_path.display().to_string()),
        dump = erlang_string(&dump_path.display().to_string())
    );
    let output = run_beam_tool(
        "erl",
        &[
            "-noshell",
            "-pa",
            &runtime_ebin.display().to_string(),
            "-eval",
            &expression,
        ],
    )?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "abstract-forms instrumentation failed for {} with status {:?}\n{}{}",
            source_path.display(),
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into())
    }
}

fn write_recorder_metadata(
    out_dir: &Path,
    source_root: &Path,
    trace_functions: &[TraceFunctionSpec],
    step_locations: &[TraceLocationSpec],
    variable_slot_templates: &[ManifestVariableSlotTemplate],
    source_maps: &[SparseSourceMap],
    transformed_form_dumps: &[TransformedFormsDump],
) -> Result<(Vec<ManifestArtifact>, Vec<SourceMapArtifact>), Box<dyn Error>> {
    let metadata_root = out_dir.join("recorder_metadata");
    let manifests_root = metadata_root.join("manifests");
    let source_maps_root = metadata_root.join("source_maps");
    fs::create_dir_all(&manifests_root)?;
    fs::create_dir_all(&source_maps_root)?;

    let source_map_artifacts =
        write_source_map_artifacts(source_root, &source_maps_root, source_maps)?;
    let manifest_artifacts = write_module_manifests(
        source_root,
        &manifests_root,
        trace_functions,
        step_locations,
        variable_slot_templates,
        &source_map_artifacts,
    )?;
    for dump in transformed_form_dumps {
        if !Path::new(&dump.runtime_path).is_file() {
            return Err(format!("missing transformed-forms dump {}", dump.runtime_path).into());
        }
    }

    Ok((manifest_artifacts, source_map_artifacts))
}

fn write_source_map_artifacts(
    source_root: &Path,
    source_maps_root: &Path,
    source_maps: &[SparseSourceMap],
) -> Result<Vec<SourceMapArtifact>, Box<dyn Error>> {
    let mut artifacts = Vec::new();
    for (index, source_map) in source_maps.iter().enumerate() {
        let filename = format!(
            "{:03}-{}.json",
            index + 1,
            safe_filename(&project_relative_path(
                source_root,
                Path::new(&source_map.generated_path)
            ))
        );
        let trace_copy_path = format!("recorder_metadata/source_maps/{filename}");
        let destination = source_maps_root.join(filename);
        let json = serde_json::to_vec_pretty(source_map)?;
        fs::write(&destination, json)?;
        artifacts.push(SourceMapArtifact {
            source_language: source_map.source_language.clone(),
            generated_build_path: source_map.generated_path.clone(),
            original_build_path: source_map.original_path.clone(),
            trace_copy_path,
        });
    }
    Ok(artifacts)
}

fn write_module_manifests(
    source_root: &Path,
    manifests_root: &Path,
    trace_functions: &[TraceFunctionSpec],
    step_locations: &[TraceLocationSpec],
    variable_slot_templates: &[ManifestVariableSlotTemplate],
    source_maps: &[SourceMapArtifact],
) -> Result<Vec<ManifestArtifact>, Box<dyn Error>> {
    let mut by_module: BTreeMap<String, Vec<TraceFunctionSpec>> = BTreeMap::new();
    for function in trace_functions {
        by_module
            .entry(function.module.clone())
            .or_default()
            .push(function.clone());
    }

    let mut artifacts = Vec::new();
    for (module, mut functions) in by_module {
        functions.sort_by(|left, right| {
            (&left.function, left.arity, left.line).cmp(&(&right.function, right.arity, right.line))
        });
        let first = functions
            .first()
            .ok_or_else(|| format!("module {module} has no functions"))?;
        let build_path = first.source_path.display().to_string();
        let project_relative = project_relative_path(source_root, &first.source_path);
        let trace_copy = trace_copy_path(source_root, &first.source_path);
        let manifest_id = manifest_id_for_module(&module);
        let source_language = first.kind.clone();
        let module_step_locations = step_locations
            .iter()
            .filter(|location| location.module == module)
            .collect::<Vec<_>>();
        let mut manifest_locations = BTreeMap::new();
        for function in &functions {
            manifest_locations.insert(
                function.location_id,
                ManifestLocation {
                    id: function.location_id,
                    build_path: function.resolved_source_path.display().to_string(),
                    project_relative_path: project_relative_path(
                        source_root,
                        &function.resolved_source_path,
                    ),
                    trace_copy_path: function.trace_copy_path.clone(),
                    line: function.resolved_line,
                    column: function.resolved_column,
                    resolution: function.resolution_strategy.clone(),
                },
            );
        }
        for location in &module_step_locations {
            manifest_locations.insert(
                location.location_id,
                ManifestLocation {
                    id: location.location_id,
                    build_path: location.resolved_source_path.display().to_string(),
                    project_relative_path: project_relative_path(
                        source_root,
                        &location.resolved_source_path,
                    ),
                    trace_copy_path: location.trace_copy_path.clone(),
                    line: location.resolved_line,
                    column: location.resolved_column,
                    resolution: location.resolution_strategy.clone(),
                },
            );
        }
        let function_keys = functions
            .iter()
            .map(|function| function.function_key.clone())
            .collect::<std::collections::HashSet<_>>();
        let mut slots = functions
            .iter()
            .flat_map(|function| {
                (0..function.arity).map(|slot| ManifestVariableSlotTemplate {
                    function_key: function.function_key.clone(),
                    slot,
                    name: format!("_arg{slot}"),
                    source: "runtime_call_arg".to_string(),
                })
            })
            .collect::<Vec<_>>();
        slots.extend(
            variable_slot_templates
                .iter()
                .filter(|slot| function_keys.contains(&slot.function_key))
                .cloned(),
        );
        slots.sort_by(|left, right| {
            (&left.function_key, left.slot, &left.name).cmp(&(
                &right.function_key,
                right.slot,
                &right.name,
            ))
        });
        slots.dedup_by(|left, right| {
            left.function_key == right.function_key && left.slot == right.slot
        });

        let manifest = ModuleManifest {
            schema: "codetracer.beam.module-manifest.v1".to_string(),
            encoding: "json".to_string(),
            manifest_id: manifest_id.clone(),
            module: ManifestModuleIdentity {
                name: module.clone(),
                source_language,
                build_path: build_path.clone(),
                project_relative_path: project_relative.clone(),
                trace_copy_path: trace_copy.clone(),
            },
            functions: functions
                .iter()
                .map(|function| ManifestFunction {
                    key: function.function_key.clone(),
                    name: function.function.clone(),
                    arity: function.arity,
                    visibility: "unknown".to_string(),
                    location_id: function.location_id,
                    clause_ids: vec![function.clause_id],
                    traceable: true,
                })
                .collect(),
            locations: manifest_locations.into_values().collect(),
            clauses: functions
                .iter()
                .map(|function| ManifestClause {
                    id: function.clause_id,
                    function_key: function.function_key.clone(),
                    location_id: function.location_id,
                })
                .collect(),
            variable_slot_templates: slots,
            traceable_mfas: functions
                .iter()
                .map(|function| ManifestMfa {
                    module: function.module.clone(),
                    function: function.function.clone(),
                    arity: function.arity,
                })
                .collect(),
            source_maps: source_maps
                .iter()
                .filter(|source_map| {
                    functions.iter().any(|function| {
                        source_map.generated_build_path
                            == function.source_path.display().to_string()
                    }) || module_step_locations.iter().any(|location| {
                        source_map.generated_build_path
                            == location.source_path.display().to_string()
                    })
                })
                .map(|source_map| source_map.trace_copy_path.clone())
                .collect(),
        };

        let reparsed = decode_manifest_json(&encode_manifest_json(&manifest)?)?;
        if reparsed.schema != manifest.schema || reparsed.manifest_id != manifest.manifest_id {
            return Err(format!("manifest JSON roundtrip failed for module {module}").into());
        }

        let filename = format!("{}.manifest.json", safe_filename(&module));
        let trace_copy_path = format!("recorder_metadata/manifests/{filename}");
        let destination = manifests_root.join(filename);
        fs::write(&destination, encode_manifest_json(&manifest)?)?;
        artifacts.push(ManifestArtifact {
            module,
            manifest_id,
            encoding: "json".to_string(),
            schema: "codetracer.beam.module-manifest.v1".to_string(),
            build_path,
            trace_copy_path,
            runtime_path: destination.display().to_string(),
        });
    }
    Ok(artifacts)
}

fn encode_manifest_json(manifest: &ModuleManifest) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec_pretty(manifest)
}

fn decode_manifest_json(bytes: &[u8]) -> Result<ModuleManifest, serde_json::Error> {
    serde_json::from_slice(bytes)
}

fn safe_filename(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn discover_trace_functions(
    source_root: &Path,
    source_paths: &[PathBuf],
    source_maps: &[SparseSourceMap],
) -> io::Result<Vec<TraceFunctionSpec>> {
    let mut functions = Vec::new();
    for source_path in source_paths {
        match source_path
            .extension()
            .and_then(|extension| extension.to_str())
        {
            Some("ex" | "exs") => collect_elixir_trace_functions(
                source_root,
                source_maps,
                source_path,
                &mut functions,
            )?,
            Some("erl") => collect_erlang_trace_functions(
                source_root,
                source_maps,
                source_path,
                &mut functions,
            )?,
            _ => {}
        }
    }
    functions.sort_by(|left, right| {
        (
            &left.module,
            &left.function,
            left.arity,
            &left.source_path,
            left.line,
        )
            .cmp(&(
                &right.module,
                &right.function,
                right.arity,
                &right.source_path,
                right.line,
            ))
    });
    functions.dedup_by(|left, right| {
        left.module == right.module
            && left.function == right.function
            && left.arity == right.arity
            && left.source_path == right.source_path
            && left.line == right.line
    });
    Ok(functions)
}

fn collect_elixir_trace_functions(
    source_root: &Path,
    source_maps: &[SparseSourceMap],
    source_path: &Path,
    functions: &mut Vec<TraceFunctionSpec>,
) -> io::Result<()> {
    let text = fs::read_to_string(source_path)?;
    let mut module = None;

    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if module.is_none() {
            if let Some(name) = trimmed.strip_prefix("defmodule ") {
                module = Some(format!("Elixir.{}", take_identifier(name)));
            }
        }

        for prefix in ["def ", "defp "] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let Some(module) = &module else {
                    continue;
                };
                let function = take_identifier(rest).trim_start_matches(':').to_string();
                if function.is_empty() || function == "module" {
                    continue;
                }
                let arity = arity_from_elixir_def(rest);
                functions.push(trace_function_spec(TraceFunctionInput {
                    source_root,
                    source_maps,
                    module,
                    function: &function,
                    arity,
                    kind: "elixir",
                    source_path,
                    line: (index + 1) as i64,
                }));
            }
        }
    }

    Ok(())
}

fn collect_erlang_trace_functions(
    source_root: &Path,
    source_maps: &[SparseSourceMap],
    source_path: &Path,
    functions: &mut Vec<TraceFunctionSpec>,
) -> io::Result<()> {
    let text = fs::read_to_string(source_path)?;
    let mut module = None;

    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("-module(") {
            module = rest
                .split_once(')')
                .map(|(name, _)| name.trim().trim_matches('\'').to_string());
            continue;
        }
        if trimmed.starts_with('%') || trimmed.starts_with('-') || !trimmed.contains("->") {
            continue;
        }
        let Some((name, rest)) = trimmed.split_once('(') else {
            continue;
        };
        let Some(module) = &module else {
            continue;
        };
        let function = name.trim().trim_matches('\'').to_string();
        if function.is_empty() || !is_erlang_function_name(&function) {
            continue;
        }
        let Some(arity) = arity_from_args(rest) else {
            continue;
        };
        functions.push(trace_function_spec(TraceFunctionInput {
            source_root,
            source_maps,
            module,
            function: &function,
            arity,
            kind: "erlang",
            source_path,
            line: (index + 1) as i64,
        }));
    }

    Ok(())
}

struct TraceFunctionInput<'a> {
    source_root: &'a Path,
    source_maps: &'a [SparseSourceMap],
    module: &'a str,
    function: &'a str,
    arity: u32,
    kind: &'a str,
    source_path: &'a Path,
    line: i64,
}

fn trace_function_spec(input: TraceFunctionInput<'_>) -> TraceFunctionSpec {
    let TraceFunctionInput {
        source_root,
        source_maps,
        module,
        function,
        arity,
        kind,
        source_path,
        line,
    } = input;
    let source_path = normalize_build_path(source_path);
    let resolved = resolve_source_location(source_root, source_maps, &source_path, line, None);
    let function_key = format!("{module}.{function}/{arity}");
    let location_id = stable_id(&format!("{function_key}:location:{line}"));
    let clause_id = stable_id(&format!("{function_key}:clause:{line}"));

    TraceFunctionSpec {
        module: module.to_string(),
        function: function.to_string(),
        arity,
        kind: kind.to_string(),
        source_path,
        line,
        manifest_id: manifest_id_for_module(module),
        function_key,
        location_id,
        clause_id,
        resolved_source_path: PathBuf::from(&resolved.build_path),
        resolved_line: resolved.line,
        resolved_column: resolved.column,
        resolution_strategy: resolved.resolution,
        trace_copy_path: resolved.trace_copy_path,
    }
}

fn take_identifier(text: &str) -> String {
    text.trim_start()
        .chars()
        .take_while(|ch| {
            ch.is_alphanumeric() || *ch == '_' || *ch == '.' || *ch == ':' || *ch == '!'
        })
        .collect()
}

fn arity_from_elixir_def(text: &str) -> u32 {
    let Some(after_name) = text.split_once('(').map(|(_, rest)| rest) else {
        return 0;
    };
    arity_from_args(after_name).unwrap_or(0)
}

/// Counts the arguments of a function head from the text that follows its
/// opening parenthesis, up to the parenthesis that closes it. Only commas at
/// the top level separate arguments: those inside a nested tuple, list, map,
/// binary or call, or inside a string, quoted atom or character literal, do
/// not. `None` when the argument list does not close within `text`.
fn arity_from_args(text: &str) -> Option<u32> {
    let mut chars = text.chars().peekable();
    let mut depth = 0u32;
    let mut separators = 0u32;
    let mut empty = true;
    let mut previous: Option<char> = None;
    while let Some(ch) = chars.next() {
        match ch {
            ')' if depth == 0 => return Some(if empty { 0 } else { separators + 1 }),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            '<' if chars.peek() == Some(&'<') => {
                chars.next();
                depth += 1;
            }
            '>' if chars.peek() == Some(&'>') => {
                chars.next();
                depth = depth.saturating_sub(1);
            }
            ',' if depth == 0 => separators += 1,
            '"' | '\'' => {
                while let Some(quoted) = chars.next() {
                    if quoted == '\\' {
                        chars.next();
                    } else if quoted == ch {
                        break;
                    }
                }
            }
            // A character literal, `$c` in Erlang or `?c` in Elixir, maybe
            // escaped. Not after a name character: Elixir names and atoms can
            // end in `?`. After an Erlang macro's `?` it skips only the first
            // letter of the macro name.
            '$' | '?' if !previous.is_some_and(|p| p.is_alphanumeric() || p == '_') => {
                let literal = chars.next();
                if literal == Some('\\') {
                    chars.next();
                }
            }
            _ => {}
        }
        empty &= ch.is_whitespace();
        previous = Some(ch);
    }
    None
}

fn is_erlang_function_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_lowercase() || ch == '\'')
}

fn is_source_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("ex" | "exs" | "erl" | "hrl")
    )
}

/// Strip the Windows `\\?\` / `\\?\UNC\` verbatim prefix that
/// `std::fs::canonicalize` prepends on Windows.
///
/// Verbatim paths are valid for the OS but are *not* portable: DAP
/// clients (editors, IDEs), source-map consumers, and humans expect
/// ordinary `C:\dir\file` paths. Leaving the prefix in the recorded
/// trace makes the recorded source path compare unequal to the same
/// file referenced any other way. On non-Windows targets this is a
/// no-op.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

fn normalize_build_path(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(path)
        }
    });
    strip_verbatim_prefix(resolved)
}

fn project_relative_path(source_root: &Path, path: &Path) -> String {
    path.strip_prefix(source_root)
        .unwrap_or(path)
        .display()
        .to_string()
}

fn trace_copy_path(source_root: &Path, path: &Path) -> String {
    format!(
        "files/{}",
        project_relative_path(source_root, path).replace('\\', "/")
    )
}

fn manifest_id_for_module(module: &str) -> String {
    format!("beam-manifest-v1:{module}")
}

fn stable_id(text: &str) -> u32 {
    let mut hash = 2_166_136_261_u32;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}

fn resolve_source_location(
    source_root: &Path,
    source_maps: &[SparseSourceMap],
    generated_path: &Path,
    line: i64,
    column: Option<u32>,
) -> ResolvedSourceLocation {
    let generated_build_path = normalize_build_path(generated_path);
    if let Some((map, entry)) = find_source_map_entry(
        source_root,
        source_maps,
        &generated_build_path,
        line,
        column,
    ) {
        let original_path =
            normalize_build_path(&resolve_mapped_path(source_root, &map.original_path));
        return ResolvedSourceLocation {
            build_path: original_path.display().to_string(),
            trace_copy_path: trace_copy_path(source_root, &original_path),
            line: entry.original_line,
            column: entry.original_column,
            resolution: "source_map".to_string(),
        };
    }

    if generated_build_path.is_file() && line > 0 {
        return ResolvedSourceLocation {
            build_path: generated_build_path.display().to_string(),
            trace_copy_path: trace_copy_path(source_root, &generated_build_path),
            line,
            column,
            resolution: "erl_anno".to_string(),
        };
    }

    if generated_build_path.is_file() {
        return ResolvedSourceLocation {
            build_path: generated_build_path.display().to_string(),
            trace_copy_path: trace_copy_path(source_root, &generated_build_path),
            line: 1,
            column: None,
            resolution: "module_file_fallback".to_string(),
        };
    }

    ResolvedSourceLocation {
        build_path: generated_build_path.display().to_string(),
        trace_copy_path: "generated/<unknown>".to_string(),
        line: 1,
        column: None,
        resolution: "unknown_generated_fallback".to_string(),
    }
}

fn find_source_map_entry<'a>(
    source_root: &Path,
    source_maps: &'a [SparseSourceMap],
    generated_path: &Path,
    line: i64,
    column: Option<u32>,
) -> Option<(&'a SparseSourceMap, &'a SparseSourceMapEntry)> {
    source_maps.iter().find_map(|map| {
        let map_generated =
            normalize_build_path(&resolve_mapped_path(source_root, &map.generated_path));
        if map_generated != generated_path {
            return None;
        }
        map.mappings
            .iter()
            .find(|entry| {
                entry.generated_line == line
                    && (entry.generated_column.is_none() || entry.generated_column == column)
            })
            .map(|entry| (map, entry))
    })
}

fn resolve_mapped_path(source_root: &Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        source_root.join(path)
    }
}

fn copy_sources(
    out_dir: &Path,
    source_root: &Path,
    source_paths: &[PathBuf],
) -> io::Result<Vec<CopiedSource>> {
    let compatibility_bundle_root = out_dir.join("source_map");
    let files_bundle_root = out_dir.join("files");
    let mut copied = Vec::new();
    for source_path in source_paths {
        let source_path = normalize_build_path(source_path);
        let relative = bundle_relative_path(source_root, &source_path);
        let destination = compatibility_bundle_root.join(&relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&source_path, &destination)?;
        let files_destination = files_bundle_root.join(&relative);
        if let Some(parent) = files_destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&source_path, &files_destination)?;
        let project_relative_path = relative.display().to_string();
        let trace_copy_path = format!("files/{}", project_relative_path.replace('\\', "/"));
        copied.push(CopiedSource {
            source_path: source_path.display().to_string(),
            bundle_path: destination.display().to_string(),
            build_path: source_path.display().to_string(),
            project_relative_path,
            trace_copy_path,
        });
    }
    Ok(copied)
}

fn bundle_relative_path(source_root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(source_root)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty() && !relative.is_absolute())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from("external").join(safe_filename(&path.display().to_string()))
        })
}

fn wrap_elixir_expression(expression: &str, runtime: &RuntimeSession) -> String {
    let runtime_ebin = runtime
        .runtime_ebin
        .as_ref()
        .map(|path| elixir_charlist(&path.display().to_string()))
        .unwrap_or_else(|| "~c\"\"".to_string());
    let instrumented_path = runtime
        .instrumented_ebin
        .as_ref()
        .map(|path| {
            format!(
                ":code.add_patha({}); ",
                elixir_charlist(&path.display().to_string())
            )
        })
        .unwrap_or_default();
    // The whole wrapped program is emitted on a SINGLE line, using `;`
    // statement separators rather than newlines. On Windows this
    // expression is handed to `mix run -e` through `cmd /c`, and an
    // embedded newline would terminate the cmd command line regardless
    // of quoting. `;` is an equivalent Elixir statement separator and
    // `try do … after … end` is valid inline.
    format!(
        ":code.add_patha({runtime_ebin}); {instrumented_path}{{:ok, [ct_runtime_options]}} = :file.consult({options_path}); {purge_modules}:ok = :codetracer_erlang_runtime.start_session(ct_runtime_options); try do {expression} after :ok = :codetracer_erlang_runtime.stop_session(:normal) end",
        runtime_ebin = runtime_ebin,
        instrumented_path = instrumented_path,
        purge_modules = "ct_runtime_options |> Keyword.fetch!(:trace_functions) |> Enum.map(&elem(&1, 0)) |> Enum.uniq() |> Enum.each(fn ct_module -> :code.purge(ct_module); :code.delete(ct_module) end); ",
        options_path = elixir_charlist(&runtime.runtime_options_path().display().to_string())
    )
}

/// Wrap `Module:Function(Args)` in a recording session.
///
/// `args_literal` is an Erlang term source string for the argument LIST:
/// `"[]"` for the `erl -s Module Function` contract (arity 0) and
/// `["arg", …]` for the `escript` contract, whose entry point is `main/1`.
fn wrap_erlang_entrypoint(
    module: &str,
    function: &str,
    args_literal: &str,
    runtime: &RuntimeSession,
) -> String {
    format!(
        "{{ok,[CTRuntimeOptions]}} = file:consult({options_path}), codetracer_erlang_runtime:start_session(CTRuntimeOptions), try apply({module}, {function}, {args}) of _ -> codetracer_erlang_runtime:stop_session(normal), halt(0) catch Class:Reason:Stack -> codetracer_erlang_runtime:stop_session({{Class,Reason}}), erlang:raise(Class, Reason, Stack) end.",
        options_path = erlang_string(&runtime.runtime_options_path().display().to_string()),
        module = erlang_atom(module),
        function = erlang_atom(function),
        args = args_literal
    )
}

fn wrap_rebar3_shell_eval(expression: &str, runtime: &RuntimeSession) -> String {
    let runtime_ebin = runtime
        .runtime_ebin
        .as_ref()
        .map(|path| erlang_string(&path.display().to_string()))
        .unwrap_or_else(|| "\"\"".to_string());
    let instrumented_path = runtime
        .instrumented_ebin
        .as_ref()
        .map(|path| {
            format!(
                "code:add_patha({}),",
                erlang_string(&path.display().to_string())
            )
        })
        .unwrap_or_default();
    let expression = erlang_eval_expression_body(expression);
    format!(
        "code:add_patha({runtime_ebin}),{instrumented_path}{{ok,[CTRuntimeOptions]}} = file:consult({options_path}), {purge_modules}codetracer_erlang_runtime:start_session(CTRuntimeOptions), try begin {expression} end of _ -> codetracer_erlang_runtime:stop_session(normal), halt(0) catch Class:Reason:Stack -> codetracer_erlang_runtime:stop_session({{Class,Reason}}), erlang:raise(Class, Reason, Stack) end.",
        runtime_ebin = runtime_ebin,
        instrumented_path = instrumented_path,
        purge_modules = "lists:foreach(fun(CTModule) -> code:purge(CTModule), code:delete(CTModule) end, lists:usort([element(1, CTFun) || CTFun <- proplists:get_value(trace_functions, CTRuntimeOptions, [])])),",
        options_path = erlang_string(&runtime.runtime_options_path().display().to_string()),
        expression = expression
    )
}

fn erlang_eval_expression_body(expression: &str) -> String {
    expression
        .trim()
        .strip_suffix('.')
        .unwrap_or_else(|| expression.trim())
        .trim()
        .to_string()
}

fn erlang_runtime_options(runtime: &RuntimeSession) -> String {
    let mut extras = String::new();
    extras.push_str(&format!(
        ",{{tracer_backend,{}}}",
        runtime.tracer_backend.as_str()
    ));
    if let Some(limit) = runtime.tracer_queue_limit {
        extras.push_str(&format!(",{{queue_limit,{limit}}}"));
    }
    if let Some(policy) = runtime.tracer_overflow_policy {
        extras.push_str(&format!(",{{overflow_policy,{}}}", policy.as_str()));
    }
    format!(
        "[{{session_file,{session_file}}},{{source_paths,{source_paths}}},{{manifest_paths,{manifest_paths}}},{{trace_functions,{trace_functions}}},{{capture_messages,{capture_messages}}}{extras}]",
        session_file = erlang_string(&runtime.session_file.display().to_string()),
        source_paths = erlang_string_list(&runtime.source_paths),
        manifest_paths = erlang_string_vec(
            &runtime
                .manifests
                .iter()
                .map(|manifest| manifest.runtime_path.clone())
                .collect::<Vec<_>>()
        ),
        trace_functions = erlang_trace_function_list(&runtime.trace_functions),
        capture_messages = runtime.capture_messages,
        extras = extras
    )
}

fn erlang_string_list(paths: &[PathBuf]) -> String {
    let values = paths
        .iter()
        .map(|path| erlang_string(&path.display().to_string()))
        .collect::<Vec<_>>();
    format!("[{}]", values.join(","))
}

fn erlang_string_vec(values: &[String]) -> String {
    let values = values
        .iter()
        .map(|value| erlang_string(value))
        .collect::<Vec<_>>();
    format!("[{}]", values.join(","))
}

fn erlang_trace_function_list(functions: &[TraceFunctionSpec]) -> String {
    let values = functions
        .iter()
        .map(|function| {
            format!(
                "{{{module},{name},{arity},{kind},{source_path},{line},{manifest_id},{function_key},{location_id},{clause_id},{resolved_source_path},{resolved_line},{resolved_column},{resolution_strategy},{trace_copy_path}}}",
                module = erlang_atom(&function.module),
                name = erlang_atom(&function.function),
                arity = function.arity,
                kind = erlang_string(&function.kind),
                source_path = erlang_string(&function.source_path.display().to_string()),
                line = function.line,
                manifest_id = erlang_string(&function.manifest_id),
                function_key = erlang_string(&function.function_key),
                location_id = function.location_id,
                clause_id = function.clause_id,
                resolved_source_path = erlang_string(&function.resolved_source_path.display().to_string()),
                resolved_line = function.resolved_line,
                resolved_column = optional_u32_erlang(function.resolved_column),
                resolution_strategy = erlang_string(&function.resolution_strategy),
                trace_copy_path = erlang_string(&function.trace_copy_path)
            )
        })
        .collect::<Vec<_>>();
    format!("[{}]", values.join(","))
}

fn optional_u32_erlang(value: Option<u32>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "undefined".to_string())
}

fn elixir_charlist(value: &str) -> String {
    format!("~c\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// An Elixir binary literal (`"…"`), as opposed to [`elixir_charlist`]'s
/// `~c"…"`. `Code.require_file/1` wants a binary path.
fn elixir_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn erlang_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn erlang_atom(value: &str) -> String {
    // Elixir-generated names such as __info__ start with an underscore,
    // which Erlang parses as a variable. Quoting also handles reserved words
    // and operator names without maintaining a second Erlang lexer here.
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn extract_erl_start_function(args: &mut Vec<String>) -> Option<(String, String)> {
    let mut index = 0;
    while index < args.len() {
        if args[index] == "-s" {
            let module = args.get(index + 1)?.clone();
            let function = args
                .get(index + 2)
                .filter(|value| !value.starts_with('-'))
                .cloned()
                .unwrap_or_else(|| "start".to_string());
            if module != "init" {
                let remove_count = if args
                    .get(index + 2)
                    .is_some_and(|value| !value.starts_with('-'))
                {
                    3
                } else {
                    2
                };
                args.drain(index..index + remove_count);
                return Some((module, function));
            }
        }
        index += 1;
    }
    None
}

fn remove_erl_init_stop(args: &mut Vec<String>) {
    let mut index = 0;
    while index + 2 < args.len() {
        if args[index] == "-s" && args[index + 1] == "init" && args[index + 2] == "stop" {
            args.drain(index..index + 3);
        } else {
            index += 1;
        }
    }
}

fn remove_root_mfa_start(args: &mut Vec<String>, root_mfa: &RootMfa) {
    let mut index = 0;
    while index + 1 < args.len() {
        if args[index] == "-s" && args[index + 1] == root_mfa.module {
            let remove_count = if args
                .get(index + 2)
                .is_some_and(|value| !value.starts_with('-'))
            {
                3
            } else {
                2
            };
            args.drain(index..index + remove_count);
            return;
        }
        index += 1;
    }
}

/// Windows executable suffixes stripped from a launch command's file name.
///
/// The desktop core resolves the BEAM launchers with Nim's `findExe`
/// (`elixirExe` / `escriptExe`, `codetracer/src/common/paths.nim`), which on
/// Windows returns `…\elixir.bat` / `…\escript.cmd`. Without stripping, the
/// launch target would be classified by the name `elixir.bat`, which matches
/// nothing — so a Windows `ct record foo.ex` would fall through to the
/// non-BEAM path and record nothing at all. Case-insensitive, and only
/// applied when a non-empty stem remains.
const EXECUTABLE_SUFFIXES: [&str; 3] = [".exe", ".bat", ".cmd"];

fn target_program_name(target_command: &str) -> String {
    let name = Path::new(target_command)
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or(target_command);
    let lowered = name.to_ascii_lowercase();
    for suffix in EXECUTABLE_SUFFIXES {
        if lowered.ends_with(suffix) && name.len() > suffix.len() {
            return name[..name.len() - suffix.len()].to_string();
        }
    }
    name.to_string()
}

fn recording_anchor_path(target_command: &str) -> PathBuf {
    let path = PathBuf::from(target_command);
    if path.is_absolute() {
        path
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn panic_payload(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "writer initialization panicked".to_string()
    }
}

#[derive(Serialize)]
struct CompatibilityTraceMeta<'a> {
    language: &'static str,
    recorder: &'static str,
    recorder_version: &'static str,
    format: &'static str,
    subcommand: &'a str,
    target: CompatibilityTarget<'a>,
    artifacts: CompatibilityArtifacts,
    runtime_session: CompatibilityRuntimeSession,
    sources: &'a [CopiedSource],
    manifests: &'a [ManifestArtifact],
    source_maps: &'a [SourceMapArtifact],
    transformed_form_dumps: &'a [TransformedFormsDump],
    metadata_contract: CompatibilityMetadataContract,
}

#[derive(Serialize)]
struct CompatibilityTarget<'a> {
    command: &'a str,
    args: &'a [String],
    argv: &'a [String],
    exit_code: i32,
}

#[derive(Serialize)]
struct CompatibilityArtifacts {
    ctfs: String,
}

#[derive(Serialize)]
struct CompatibilityRuntimeSession {
    mode: &'static str,
    delivered: bool,
    root_thread_id: u64,
    root_pid: Option<String>,
    sidecar: String,
    source_root: String,
    injection_decision: String,
}

#[derive(Serialize)]
struct CompatibilityMetadataContract {
    manifest_schema: &'static str,
    manifest_encoding: &'static str,
    source_map_schema: &'static str,
    source_location_resolver_order: [&'static str; 4],
}

fn write_trace_meta_json(
    session: &RecordingSession,
    runtime_result: &RuntimeDelivery,
    target_exit_code: i32,
) -> Result<(), Box<dyn Error>> {
    let meta = CompatibilityTraceMeta {
        language: detect_target_language(&session.options.target[0]),
        recorder: BINARY_NAME,
        recorder_version: VERSION,
        format: "ctfs",
        subcommand: session.subcommand,
        target: CompatibilityTarget {
            command: &session.options.target[0],
            args: &session.options.target[1..],
            argv: &session.options.target,
            exit_code: target_exit_code,
        },
        artifacts: CompatibilityArtifacts {
            ctfs: format!("{}.ct", session.program_name),
        },
        runtime_session: CompatibilityRuntimeSession {
            mode: match session.runtime.mode {
                RuntimeMode::Beam => "beam",
                RuntimeMode::NonBeam => "non_beam",
            },
            delivered: runtime_result.delivered,
            root_thread_id: runtime_result.root_thread_id,
            root_pid: runtime_result.root_pid.clone(),
            sidecar: session.runtime.session_file.display().to_string(),
            source_root: session.runtime.source_root.display().to_string(),
            injection_decision: session.prepared_target.injection_decision.clone(),
        },
        sources: &session.runtime.copied_sources,
        manifests: &session.runtime.manifests,
        source_maps: &session.runtime.source_maps,
        transformed_form_dumps: &session.runtime.transformed_form_dumps,
        metadata_contract: CompatibilityMetadataContract {
            manifest_schema: "codetracer.beam.module-manifest.v1",
            manifest_encoding: "json",
            source_map_schema: "codetracer.beam.sourcemap.v1",
            source_location_resolver_order: [
                "source_map",
                "erl_anno",
                "module_file_fallback",
                "unknown_generated_fallback",
            ],
        },
    };
    let json = serde_json::to_vec_pretty(&meta)?;
    fs::write(session.out_dir.join("trace_meta.json"), json)?;
    Ok(())
}

#[derive(Debug)]
struct FixtureOptions {
    out_dir: PathBuf,
}

fn write_fixture(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let options = parse_fixture_options(args)?;
    fs::create_dir_all(&options.out_dir)?;

    let summary = write_ctfs_fixture(&options.out_dir)?;

    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

fn parse_fixture_options(args: Vec<String>) -> Result<FixtureOptions, Box<dyn Error>> {
    let mut out_dir = out_dir_env();

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-o" | "--out-dir" => {
                let Some(value) = iter.next() else {
                    return Err(format!("{arg} requires a directory").into());
                };
                out_dir = Some(PathBuf::from(value));
            }
            other => return Err(format!("unexpected writer-fixture argument: {other}").into()),
        }
    }

    Ok(FixtureOptions {
        out_dir: out_dir.unwrap_or_else(|| PathBuf::from("trace-out")),
    })
}

#[derive(Serialize)]
struct FixtureSummary {
    status: &'static str,
    format: &'static str,
    writer: &'static str,
    reader: &'static str,
    trace_path: String,
    program: String,
    workdir: String,
    path_count: u64,
    first_path: String,
    step_count: u64,
    event_count: u64,
    first_step: String,
    diagnostic_event: String,
    /// The reader's `EventLogKind` name for `diagnostic_event`.
    diagnostic_event_kind: String,
}

fn write_ctfs_fixture(out_dir: &Path) -> Result<FixtureSummary, Box<dyn Error>> {
    let source_path = fixture_source_path();
    let events_path = out_dir.join("trace.json");

    let mut writer = NimTraceWriter::new(FIXTURE_PROGRAM, &[], NimFormat::Ctfs);
    writer.set_workdir(&env::current_dir()?);
    writer.begin_writing_trace_events(&events_path)?;
    writer.start(&source_path, Line(1));
    writer.register_step(&source_path, Line(5));
    writer.register_step(&source_path, Line(6));
    writer.register_special_event(
        EventLogKind::TraceLogEvent,
        "m2",
        "ctfs writer bridge fixture",
    );
    writer.finish_writing_trace_events()?;
    writer.write_meta_dat("codetracer-beam-recorder")?;
    writer.close()?;
    drop(writer);

    let ct_path = out_dir.join(format!("{FIXTURE_PROGRAM}.ct"));
    if !ct_path.is_file() {
        return Err(format!("CTFS writer did not create {}", ct_path.display()).into());
    }

    let reader =
        NimTraceReaderHandle::open(ct_path.to_str().ok_or("trace path is not valid UTF-8")?)?;
    let path_count = reader.path_count();
    let step_count = reader.step_count();
    let event_count = reader.event_count();
    if path_count == 0 || step_count == 0 || event_count == 0 {
        return Err(format!("reader saw path_count={path_count}, step_count={step_count}, event_count={event_count}").into());
    }

    let diagnostic_json = reader.event_json(0)?;
    let diagnostic_event_kind = serde_json::from_str::<serde_json::Value>(&diagnostic_json)
        .ok()
        .and_then(|value| {
            value
                .get("kind")
                .and_then(|kind| kind.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    Ok(FixtureSummary {
        status: "ok",
        format: "ctfs",
        writer: "codetracer_trace_writer_nim",
        reader: "codetracer_trace_writer_nim::NimTraceReaderHandle",
        trace_path: ct_path.display().to_string(),
        program: reader.program(),
        workdir: reader.workdir(),
        path_count,
        first_path: reader.path(0)?,
        step_count,
        event_count,
        first_step: reader.step_json(0)?,
        diagnostic_event: decode_nim_event_content(&diagnostic_json),
        diagnostic_event_kind,
    })
}

fn decode_nim_event_content(event_json: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(event_json) else {
        return event_json.to_string();
    };
    let Some(bytes) = value.get("data").and_then(|data| data.as_array()) else {
        return event_json.to_string();
    };
    let bytes = bytes
        .iter()
        .filter_map(|byte| byte.as_u64().and_then(|value| u8::try_from(value).ok()))
        .collect::<Vec<_>>();
    String::from_utf8(bytes).unwrap_or_else(|_| event_json.to_string())
}

fn fixture_source_path() -> PathBuf {
    env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(FIXTURE_SOURCE)
}

#[derive(Debug)]
struct ReadBundleSummaryOptions {
    bundle_dir: PathBuf,
    ct_file_name: Option<String>,
}

fn parse_read_bundle_summary_options(
    args: Vec<String>,
) -> Result<ReadBundleSummaryOptions, Box<dyn Error>> {
    let mut bundle_dir: Option<PathBuf> = None;
    let mut ct_file_name: Option<String> = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-b" | "--bundle" => {
                let Some(value) = iter.next() else {
                    return Err(format!("{arg} requires a directory").into());
                };
                bundle_dir = Some(PathBuf::from(value));
            }
            "--ct-file" => {
                let Some(value) = iter.next() else {
                    return Err(format!("{arg} requires a file name").into());
                };
                ct_file_name = Some(value);
            }
            other if other.starts_with("--bundle=") => {
                bundle_dir = Some(PathBuf::from(other.trim_start_matches("--bundle=")));
            }
            other if other.starts_with("--ct-file=") => {
                ct_file_name = Some(other.trim_start_matches("--ct-file=").to_string());
            }
            other => return Err(format!("unexpected read-bundle-summary argument: {other}").into()),
        }
    }
    let bundle_dir =
        bundle_dir.ok_or_else(|| "read-bundle-summary requires --bundle DIR".to_string())?;
    Ok(ReadBundleSummaryOptions {
        bundle_dir,
        ct_file_name,
    })
}

#[derive(Serialize)]
struct BundleSummary {
    status: &'static str,
    format: &'static str,
    reader: &'static str,
    bundle_dir: String,
    ct_path: String,
    program: String,
    workdir: String,
    path_count: u64,
    step_count: u64,
    /// Request entry events decoded by the production CTFS reader.
    span_entry_steps: Vec<serde_json::Value>,
    event_count: u64,
    thread_start_count_root: u64,
    thread_switch_count_root: u64,
    thread_exit_count_root: u64,
    language: String,
    runtime_session_mode: String,
    runtime_session_delivered: bool,
    runtime_session_root_thread_id: u64,
    runtime_session_root_pid: Option<String>,
    sources: Vec<String>,
    trace_meta_format: String,
    sidecar_trace_delivered: bool,
    /// Total number of `FunctionRecord` entries in the CTFS function table,
    /// queried through `NimTraceReaderHandle::function_count`. M5 verifies
    /// recorder-owned function interning by reading these names back through
    /// the real reader.
    function_count: u64,
    /// Display names of every function the recorder interned, in the order
    /// `register_function` was called (i.e. first-sighting order).
    function_names: Vec<String>,
    /// Total number of completed `register_call` / `register_return` pairs,
    /// queried through `NimTraceReaderHandle::call_count`. M5 expects this to
    /// match the canonical-flow first-principles golden's call sequence
    /// length when the canonical fixture runs to completion.
    call_count: u64,
    /// `function_id` for each call record, in call order. Combined with
    /// `function_names` this lets the M5 tests assert on the exact recorded
    /// call sequence.
    call_function_ids: Vec<u64>,
    /// Raw call JSON returned by `NimTraceReaderHandle::call_json` for each
    /// call key. Lets the M5 reader-roundtrip test verify that calls,
    /// returns, and arg lists round-trip through the trace.
    call_json: Vec<String>,
    /// Number of `EventLogKind::Error` special events whose decoded JSON
    /// payload carries the BEAM `exception_from` schema. M5's exception
    /// fixture verification asserts this is non-zero.
    exception_from_count: u64,
    /// Decoded MFA + class metadata for every recorded `exception_from`
    /// event, so the integration test can assert on the fixture-specific
    /// crash module and function.
    exception_from_records: Vec<ExceptionFromSummary>,
    /// `target.exit_code` field copied from `trace_meta.json` so tests can
    /// verify the recorder did not swallow the target program's exit code
    /// when an exception unwound the BEAM process.
    target_exit_code: i32,
    /// Counts of `call` / `return_from` / `exception_from` lines in the
    /// runtime session sidecar, enabling tests to detect lifecycle drift
    /// before the events even reach the writer.
    sidecar_call_count: u64,
    sidecar_return_count: u64,
    sidecar_exception_from_count: u64,
    /// Total number of CTFS step-stream `thread_start` markers across every
    /// thread (root + spawned). M6 tests require >1 to confirm that spawned
    /// BEAM processes are minted as CodeTracer threads via the reader.
    thread_start_count: u64,
    /// Total number of CTFS step-stream `thread_switch` markers across every
    /// thread. M6 requires >=1 cross-process switch.
    thread_switch_count: u64,
    /// Total number of CTFS step-stream `thread_exit` markers across every
    /// thread (root + spawned). M6 tests require >1 to confirm that exited
    /// BEAM processes flushed a ThreadExit event.
    thread_exit_count: u64,
    /// Number of `process_spawn` runtime sidecar lines emitted by the
    /// `procs` / `set_on_spawn` trace flags. M6 fixture tests assert this is
    /// non-zero when child processes appear.
    process_spawn_count: u64,
    /// Number of `thread_exit` runtime sidecar lines whose origin is a
    /// runtime `{trace, Pid, exit, _}` event (i.e. process exit, not the
    /// shutdown barrier on the root). M6 tests require >=1.
    process_exit_count: u64,
    /// Number of `message_send` runtime sidecar lines (corresponding to
    /// `{trace, Pid, send, ...}` events).
    send_event_count: u64,
    /// Number of `message_receive` runtime sidecar lines (corresponding to
    /// `{trace, Pid, 'receive', ...}` events).
    receive_event_count: u64,
    /// Decoded structured send/receive payloads as recorded in the CTFS
    /// trace's `TraceLogEvent` stream under the `codetracer.beam.message.v1`
    /// schema. Surfaced through the same `NimTraceReaderHandle::event_json`
    /// path the M5 exception verification uses, so the M6 integration tests
    /// can assert on sender/recipient/payload contents read back through the
    /// real reader.
    event_log_records: Vec<MessageEventLogSummary>,

    /// What the recorded program wrote to stdout/stderr while it ran, read
    /// back out of the trace. This is the only way to answer "did the
    /// recording capture the run, or merely accompany it?" from the trace
    /// alone — a recorder that started the program and recorded nothing still
    /// lets the program print to the terminal, which is precisely how the
    /// `elixir` launch-target defect looked successful.
    recorded_output: Vec<RecordedOutputSummary>,

    /// M7: number of `*.manifest.json` files written under
    /// `recorder_metadata/manifests/` that the recorder produced for the
    /// recorded program. The runtime session also emits a `manifest_loaded`
    /// sidecar event whose `manifest_count` must agree with this value.
    manifest_count: u64,
    /// M7: alphabetically sorted list of module names extracted from the
    /// on-disk manifest files. Lets tests assert that the runtime saw the
    /// modules it recorded without parsing JSON manually.
    manifest_modules: Vec<String>,
    /// M7: per-call manifest references taken from the runtime sidecar.
    /// Each entry corresponds to a `call` event that resolved through a
    /// loaded manifest, paired with its source-location `resolution`. The
    /// list is in sidecar order so tests can verify the resolver order is
    /// honored on a real, recorded program.
    manifest_loaded_records: Vec<ManifestLoadedRecord>,
    /// M7: snapshot of the `manifest_loaded` runtime sidecar event the
    /// session emits at start. Captures the schema, encoding, and the
    /// absolute manifest paths the runtime read from disk, so tests can
    /// confirm the on-disk artifacts and the `persistent_term`-loaded set
    /// match.
    manifest_loaded_event: Option<ManifestLoadedEventSummary>,
}

#[derive(Serialize, Debug)]
struct ManifestLoadedRecord {
    event: String,
    module: String,
    function: String,
    arity: u32,
    manifest_id: String,
    function_key: String,
    location_id: u32,
    clause_id: Option<u32>,
    resolution: String,
    trace_copy_path: String,
}

#[derive(Serialize, Debug)]
struct ManifestLoadedEventSummary {
    schema: String,
    encoding: String,
    persistent_term_key: String,
    manifest_count: u64,
    manifest_paths: Vec<String>,
}

#[derive(Serialize, Debug)]
struct ExceptionFromSummary {
    schema: String,
    module: String,
    function: String,
    arity: u32,
    class: String,
}

/// One line of recorded program output, as read back from the trace.
#[derive(Serialize, Debug)]
struct RecordedOutputSummary {
    stream: String,
    text: String,
}

#[derive(Serialize, Debug)]
struct MessageEventLogSummary {
    schema: String,
    direction: String,
    tag: String,
    sender: Option<String>,
    recipient: Option<String>,
    sender_thread_id: Option<u64>,
    recipient_thread_id: Option<u64>,
    payload_repr: String,
    payload_truncated: bool,
}

/// RS-M8 — print the recorded bundle's span stream as JSON.
///
/// Decoding goes through `read_span_stream_json`, i.e. the canonical Nim
/// decoder (`initSpanStreamReader` behind `ct_spans_json`) that `ct print -f
/// http` and the Request Panel's backend both use.  The integration tests
/// assert on *that* output rather than on a second decoder written for the
/// tests, so a span the recorder wrote and the shipped reader cannot read
/// fails the suite.
///
/// `--settled` (the default) applies last-record-wins per span id — what a
/// panel displays.  `--all` returns every appended record, open ones included,
/// which is how a test checks that each request was published in flight before
/// it was settled.
fn read_spans_command(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let mut bundle_dir: Option<PathBuf> = None;
    let mut ct_file_name: Option<String> = None;
    let mut settled = true;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-b" | "--bundle" => {
                let Some(value) = iter.next() else {
                    return Err(format!("{arg} requires a directory").into());
                };
                bundle_dir = Some(PathBuf::from(value));
            }
            "--ct-file" => {
                let Some(value) = iter.next() else {
                    return Err(format!("{arg} requires a file name").into());
                };
                ct_file_name = Some(value);
            }
            "--settled" => settled = true,
            "--all" => settled = false,
            other if other.starts_with("--bundle=") => {
                bundle_dir = Some(PathBuf::from(other.trim_start_matches("--bundle=")));
            }
            other if other.starts_with("--ct-file=") => {
                ct_file_name = Some(other.trim_start_matches("--ct-file=").to_string());
            }
            other => return Err(format!("unexpected read-spans argument: {other}").into()),
        }
    }
    let bundle_dir = bundle_dir.ok_or_else(|| "read-spans requires --bundle DIR".to_string())?;
    let bundle_dir = bundle_dir.canonicalize().map_err(|error| {
        format!(
            "bundle directory not found: {}: {error}",
            bundle_dir.display()
        )
    })?;
    let ct_path = match &ct_file_name {
        Some(name) => bundle_dir.join(name),
        None => find_single_ct_file(&bundle_dir)?,
    };
    println!("{}", read_span_stream_json(&ct_path, settled)?);
    Ok(())
}

fn read_bundle_summary_command(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let options = parse_read_bundle_summary_options(args)?;
    let summary = read_bundle_summary(&options)?;
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

/// Open a recorded CTFS bundle through the same `NimTraceReaderHandle` that
/// `ctfs_writer_bridge_test.exs` uses, then emit a JSON summary covering
/// thread lifecycle counts, language metadata, and sidecar finalization. This
/// is consumed by `tests/integration/runtime_session_test.exs` so the M4
/// integration tests assert on real reader output without parsing CTFS bytes
/// themselves.
fn read_bundle_summary(
    options: &ReadBundleSummaryOptions,
) -> Result<BundleSummary, Box<dyn Error>> {
    let bundle_dir = options.bundle_dir.canonicalize().map_err(|error| {
        format!(
            "bundle directory not found: {}: {error}",
            options.bundle_dir.display()
        )
    })?;

    let ct_path = match &options.ct_file_name {
        Some(name) => bundle_dir.join(name),
        None => find_single_ct_file(&bundle_dir)?,
    };
    if !ct_path.is_file() {
        return Err(format!("CTFS bundle not found at {}", ct_path.display()).into());
    }

    let reader =
        NimTraceReaderHandle::open(ct_path.to_str().ok_or("CTFS path is not valid UTF-8")?)?;

    let mut thread_start_count_root: u64 = 0;
    let mut thread_switch_count_root: u64 = 0;
    let mut thread_exit_count_root: u64 = 0;
    let mut thread_start_count: u64 = 0;
    let mut thread_switch_count: u64 = 0;
    let mut thread_exit_count: u64 = 0;
    let mut step_threads = Vec::new();
    let mut current_thread = RUNTIME_THREAD_ID;
    for index in 0..reader.step_count() {
        let step = reader.step_json(index)?;
        let is_root = step.contains("\"thread_id\":1");
        if step.contains("\"kind\":\"thread_start\"") {
            thread_start_count += 1;
            if is_root {
                thread_start_count_root += 1;
            }
        } else if step.contains("\"kind\":\"thread_switch\"") {
            let switch: serde_json::Value = serde_json::from_str(&step)?;
            current_thread = switch["thread_id"]
                .as_u64()
                .ok_or("thread switch missing thread id")?;
            thread_switch_count += 1;
            if is_root {
                thread_switch_count_root += 1;
            }
        } else if step.contains("\"kind\":\"thread_exit\"") {
            thread_exit_count += 1;
            if is_root {
                thread_exit_count_root += 1;
            }
        }
        step_threads.push(current_thread);
    }

    // Stream flags are presence hints: writers may stamp them only at close.
    // Follow the production readers and recognize stream members structurally
    // too. Any advertised or partial stream must decode strictly; only a
    // trace with neither a flag nor any span member has no request entries.
    let mut container = CtfsReader::open(&ct_path)?;
    let meta = container.read_file("meta.dat")?;
    let has_span_members = ["spans.dat", "spans.idx", "spantype.ns"]
        .iter()
        .any(|name| container.file_size(name).is_some());
    let spans: Vec<serde_json::Value> =
        if read_meta_dat_flags(&meta)? & FLAG_HAS_SPAN_STREAM != 0 || has_span_members {
            serde_json::from_str(&read_span_stream_json(&ct_path, true)?)?
        } else {
            Vec::new()
        };
    let span_entry_steps = spans
        .iter()
        .map(|span| {
            let index = span["start_step"].as_u64().ok_or("span entry missing")?;
            let step: serde_json::Value = serde_json::from_str(&reader.step_json(index)?)?;
            let (path, line) = reader.step_location(index)?;
            let location = serde_json::json!({"path": reader.path(path)?, "line": line});
            Ok(serde_json::json!({"span_id": span["span_id"], "step_index": index, "thread_id": step_threads[index as usize], "step": step, "location": location}))
        })
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;

    let trace_meta_path = bundle_dir.join("trace_meta.json");
    let trace_meta_text = fs::read_to_string(&trace_meta_path).map_err(|error| {
        format!(
            "failed to read trace_meta.json at {}: {error}",
            trace_meta_path.display()
        )
    })?;
    let trace_meta: serde_json::Value = serde_json::from_str(&trace_meta_text)?;

    let language = trace_meta
        .get("language")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    let trace_meta_format = trace_meta
        .get("format")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    let runtime_session = trace_meta.get("runtime_session");
    let runtime_session_mode = runtime_session
        .and_then(|value| value.get("mode"))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    let runtime_session_delivered = runtime_session
        .and_then(|value| value.get("delivered"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let runtime_session_root_thread_id = runtime_session
        .and_then(|value| value.get("root_thread_id"))
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let runtime_session_root_pid = runtime_session
        .and_then(|value| value.get("root_pid"))
        .and_then(|value| value.as_str())
        .map(|value| value.to_string());

    let sources = trace_meta
        .get("sources")
        .and_then(|value| value.as_array())
        .map(|sources| {
            sources
                .iter()
                .filter_map(|source| {
                    source
                        .get("trace_copy_path")
                        .and_then(|value| value.as_str())
                        .map(|value| value.to_string())
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let sidecar_path = bundle_dir.join("runtime_session.jsonl");
    let sidecar_text = fs::read_to_string(&sidecar_path).unwrap_or_default();
    let sidecar_trace_delivered = sidecar_text.contains("\"event\":\"trace_delivered\"");
    let mut sidecar_call_count: u64 = 0;
    let mut sidecar_return_count: u64 = 0;
    let mut sidecar_exception_from_count: u64 = 0;
    let mut process_spawn_count: u64 = 0;
    let mut process_exit_count: u64 = 0;
    let mut send_event_count: u64 = 0;
    let mut receive_event_count: u64 = 0;
    let mut manifest_loaded_event: Option<ManifestLoadedEventSummary> = None;
    let mut manifest_loaded_records: Vec<ManifestLoadedRecord> = Vec::new();
    for line in sidecar_text.lines() {
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let event = value.get("event").and_then(|value| value.as_str());
        match event {
            Some("call") => {
                sidecar_call_count += 1;
                if let Some(manifest_id) = value
                    .get("manifest_id")
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.is_empty())
                {
                    let function_key = value
                        .get("function_key")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let location_id = value
                        .get("location_id")
                        .and_then(|value| value.as_u64())
                        .map(|value| value as u32)
                        .unwrap_or(0);
                    let clause_id = value
                        .get("clause_id")
                        .and_then(|value| value.as_u64())
                        .map(|value| value as u32);
                    let resolution = value
                        .get("source_location")
                        .and_then(|value| value.get("resolution"))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let trace_copy_path = value
                        .get("source_location")
                        .and_then(|value| value.get("trace_copy_path"))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string();
                    manifest_loaded_records.push(ManifestLoadedRecord {
                        event: "call".to_string(),
                        module: value
                            .get("module")
                            .and_then(|value| value.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        function: value
                            .get("function")
                            .and_then(|value| value.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        arity: value
                            .get("arity")
                            .and_then(|value| value.as_u64())
                            .map(|value| value as u32)
                            .unwrap_or(0),
                        manifest_id: manifest_id.to_string(),
                        function_key,
                        location_id,
                        clause_id,
                        resolution,
                        trace_copy_path,
                    });
                }
            }
            Some("return_from") => sidecar_return_count += 1,
            Some("exception_from") => sidecar_exception_from_count += 1,
            Some("process_spawn") => process_spawn_count += 1,
            Some("thread_exit") => {
                let thread_id = value.get("thread_id").and_then(|value| value.as_u64());
                if thread_id != Some(RUNTIME_THREAD_ID) {
                    process_exit_count += 1;
                }
            }
            Some("message_send") => send_event_count += 1,
            Some("message_receive") => receive_event_count += 1,
            Some("manifest_loaded") => {
                let schema = value
                    .get("schema")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string();
                let encoding = value
                    .get("encoding")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string();
                let persistent_term_key = value
                    .get("persistent_term_key")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string();
                let manifest_count = value
                    .get("manifest_count")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                let manifest_paths = value
                    .get("manifest_paths")
                    .and_then(|value| value.as_array())
                    .map(|paths| {
                        paths
                            .iter()
                            .filter_map(|path| path.as_str().map(|value| value.to_string()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                manifest_loaded_event = Some(ManifestLoadedEventSummary {
                    schema,
                    encoding,
                    persistent_term_key,
                    manifest_count,
                    manifest_paths,
                });
            }
            _ => {}
        }
    }

    // Discover manifests written to disk under recorder_metadata/manifests/.
    // Tests use these to confirm the bundle layout matches the runtime view
    // and that every recorded module produced a real on-disk JSON manifest.
    let manifests_dir = bundle_dir.join("recorder_metadata").join("manifests");
    let mut manifest_modules: Vec<String> = Vec::new();
    let mut manifest_count: u64 = 0;
    if manifests_dir.is_dir() {
        let mut entries: Vec<PathBuf> = fs::read_dir(&manifests_dir)
            .map_err(|error| {
                format!(
                    "failed to read recorder_metadata/manifests at {}: {error}",
                    manifests_dir.display()
                )
            })?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(".manifest.json"))
            })
            .collect();
        entries.sort();
        manifest_count = entries.len() as u64;
        for path in &entries {
            let text = fs::read_to_string(path).map_err(|error| {
                format!(
                    "failed to read manifest artifact {}: {error}",
                    path.display()
                )
            })?;
            let manifest: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
                format!(
                    "invalid manifest JSON {} (M7 v1 expects codetracer.beam.module-manifest.v1): {error}",
                    path.display()
                )
            })?;
            if let Some(name) = manifest
                .get("module")
                .and_then(|value| value.get("name"))
                .and_then(|value| value.as_str())
            {
                manifest_modules.push(name.to_string());
            }
        }
    }
    manifest_modules.sort();
    manifest_modules.dedup();

    let target_exit_code = trace_meta
        .get("target")
        .and_then(|value| value.get("exit_code"))
        .and_then(|value| value.as_i64())
        .map(|value| value as i32)
        .unwrap_or(0);

    let function_count = reader.function_count();
    let mut function_names = Vec::with_capacity(function_count as usize);
    for index in 0..function_count {
        function_names.push(reader.function(index)?);
    }

    let call_count = reader.call_count();
    let mut call_function_ids = Vec::with_capacity(call_count as usize);
    let mut call_json_records = Vec::with_capacity(call_count as usize);
    for index in 0..call_count {
        let raw = reader.call_json(index)?;
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).map_err(|error| format!("invalid call_json: {error}"))?;
        let function_id = parsed
            .get("function_id")
            .and_then(|value| value.as_u64())
            .ok_or_else(|| "call record missing function_id".to_string())?;
        call_function_ids.push(function_id);
        call_json_records.push(raw);
    }

    let mut exception_from_count: u64 = 0;
    let mut exception_from_records: Vec<ExceptionFromSummary> = Vec::new();
    let mut event_log_records: Vec<MessageEventLogSummary> = Vec::new();
    let mut recorded_output: Vec<RecordedOutputSummary> = Vec::new();
    for index in 0..reader.event_count() {
        let raw = reader.event_json(index)?;
        let event: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let kind = event.get("kind").and_then(|value| value.as_str());
        let bytes = event.get("data").and_then(|value| value.as_array());
        let Some(bytes) = bytes else {
            continue;
        };
        let bytes = bytes
            .iter()
            .filter_map(|value| value.as_u64().and_then(|byte| u8::try_from(byte).ok()))
            .collect::<Vec<u8>>();
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };

        // Recorded program output. The metadata slot carries the stream name
        // the recorder wrote it under (`stdout` / `stderr`).
        let stream = reader
            .event_metadata(index)
            .ok()
            .map(|raw| String::from_utf8_lossy(&raw).into_owned())
            .unwrap_or_default();
        if stream == "stdout" || stream == "stderr" {
            recorded_output.push(RecordedOutputSummary {
                stream,
                text: text.to_string(),
            });
            continue;
        }

        let Ok(payload) = serde_json::from_str::<serde_json::Value>(text) else {
            continue;
        };
        let schema = payload
            .get("schema")
            .and_then(|value| value.as_str())
            .unwrap_or_default();

        // The reader names each kind exactly as trace-events.md
        // §"EventLogKind (u8 enum)" spells it; an exception is `Error`.
        if kind == Some("Error") && schema.contains("exception_from") {
            exception_from_count += 1;
            exception_from_records.push(ExceptionFromSummary {
                schema: schema.to_string(),
                module: payload
                    .get("module")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string(),
                function: payload
                    .get("function")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string(),
                arity: payload
                    .get("arity")
                    .and_then(|value| value.as_u64())
                    .map(|value| value as u32)
                    .unwrap_or(0),
                class: payload
                    .get("class")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string(),
            });
        }

        if schema == "codetracer.beam.message.v1" {
            event_log_records.push(MessageEventLogSummary {
                schema: schema.to_string(),
                direction: payload
                    .get("direction")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string(),
                tag: payload
                    .get("tag")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string(),
                sender: payload
                    .get("sender_pid")
                    .and_then(|value| value.as_str())
                    .map(|value| value.to_string()),
                recipient: payload
                    .get("recipient_pid")
                    .and_then(|value| value.as_str())
                    .map(|value| value.to_string()),
                sender_thread_id: payload
                    .get("sender_thread_id")
                    .and_then(|value| value.as_u64()),
                recipient_thread_id: payload
                    .get("recipient_thread_id")
                    .and_then(|value| value.as_u64()),
                payload_repr: payload
                    .get("message_repr")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string(),
                payload_truncated: payload
                    .get("message_truncated")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false),
            });
        }
    }

    Ok(BundleSummary {
        status: "ok",
        format: "ctfs",
        reader: "codetracer_trace_writer_nim::NimTraceReaderHandle",
        bundle_dir: bundle_dir.display().to_string(),
        ct_path: ct_path.display().to_string(),
        program: reader.program(),
        workdir: reader.workdir(),
        path_count: reader.path_count(),
        step_count: reader.step_count(),
        span_entry_steps,
        event_count: reader.event_count(),
        thread_start_count_root,
        thread_switch_count_root,
        thread_exit_count_root,
        language,
        runtime_session_mode,
        runtime_session_delivered,
        runtime_session_root_thread_id,
        runtime_session_root_pid,
        sources,
        trace_meta_format,
        sidecar_trace_delivered,
        function_count,
        function_names,
        call_count,
        call_function_ids,
        call_json: call_json_records,
        exception_from_count,
        exception_from_records,
        target_exit_code,
        sidecar_call_count,
        sidecar_return_count,
        sidecar_exception_from_count,
        thread_start_count,
        thread_switch_count,
        thread_exit_count,
        process_spawn_count,
        process_exit_count,
        send_event_count,
        receive_event_count,
        event_log_records,
        recorded_output,
        manifest_count,
        manifest_modules,
        manifest_loaded_records,
        manifest_loaded_event,
    })
}

fn find_single_ct_file(bundle_dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let mut matches = Vec::new();
    for entry in fs::read_dir(bundle_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|value| value.to_str()) == Some("ct") {
            matches.push(path);
        }
    }
    match matches.len() {
        0 => Err(format!("no .ct files found in bundle dir {}", bundle_dir.display()).into()),
        1 => Ok(matches.remove(0)),
        _ => Err(format!(
            "multiple .ct files found in bundle dir {}; pass --ct-file NAME",
            bundle_dir.display()
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compile_runtime_app_with, detect_target_language, is_beam_target, parse_fixture_options,
        parse_record_options, run_beam_tool, runtime_compiler_for_target, ParsedRecordCommand,
        RuntimeCompiler, RUNTIME_APP_NAME,
    };
    use std::{fs, io};

    // Only wrapper generation is under test here; RuntimeSession::prepare uses
    // a non-BEAM command so no compiler/launcher is substituted or mocked.
    fn wrapper_test_session(out_dir: &std::path::Path) -> super::RuntimeSession {
        let args = vec![
            "--out-dir".into(),
            out_dir.display().to_string(),
            "--".into(),
            "sh".into(),
        ];
        let ParsedRecordCommand::Record(options) = parse_record_options(args).unwrap() else {
            panic!("expected record options");
        };
        let mut runtime = super::RuntimeSession::prepare(&options).unwrap();
        runtime.mode = super::RuntimeMode::Beam;
        runtime.runtime_ebin = Some(out_dir.join("runtime_ebin"));
        runtime.instrumented_ebin = Some(out_dir.join("instrumented_ebin"));
        runtime
    }

    #[test]
    fn runtime_wrapper_size_does_not_grow_with_functions_or_modules() {
        let mut runtime = wrapper_test_session(std::path::Path::new("/tmp/wrapper-options"));
        let wrappers = |runtime: &super::RuntimeSession| {
            [
                super::wrap_elixir_expression("Example.main()", runtime),
                super::wrap_erlang_entrypoint("example", "main", "[]", runtime),
                super::wrap_rebar3_shell_eval("example:main().", runtime),
            ]
        };
        let initial_lengths = wrappers(&runtime).map(|wrapper| wrapper.len());
        for index in 0..1000 {
            runtime
                .trace_functions
                .push(super::trace_function_spec(super::TraceFunctionInput {
                    source_root: std::path::Path::new("/tmp"),
                    source_maps: &[],
                    module: &format!("module_{index}"),
                    function: "main",
                    arity: 0,
                    kind: "erlang",
                    source_path: std::path::Path::new("/tmp/project/src/example.erl"),
                    line: 1,
                }));
        }
        assert!(super::erlang_runtime_options(&runtime).len() > 131_072);
        assert_eq!(
            wrappers(&runtime).map(|wrapper| wrapper.len()),
            initial_lengths
        );
    }

    #[test]
    fn runtime_options_are_written_completely_and_write_errors_are_bootstrap_errors() {
        let out_dir = std::env::temp_dir().join(format!(
            "beam-runtime-options-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&out_dir).unwrap();
        let runtime = wrapper_test_session(&out_dir);
        let args = ["--", "mix", "run", "-e", "IO.puts(:ok)"].map(String::from);
        let ParsedRecordCommand::Record(options) = parse_record_options(args.to_vec()).unwrap()
        else {
            panic!("expected record options");
        };
        runtime.prepare_target(&options).unwrap();
        let options_path = runtime.runtime_options_path();
        assert_eq!(
            fs::read_to_string(&options_path).unwrap(),
            format!("{}.\n", super::erlang_runtime_options(&runtime))
        );
        fs::remove_file(&options_path).unwrap();
        fs::create_dir(&options_path).unwrap();
        let error = runtime.prepare_target(&options).unwrap_err();
        assert_eq!(error.code, "runtime_bootstrap_failed");
        assert!(error
            .detail
            .unwrap()
            .contains(&options_path.display().to_string()));
        fs::remove_dir_all(out_dir).unwrap();
    }

    /// The five launch commands this recorder claims to instrument, and the
    /// source language each one implies. `elixir` and `escript` are the two
    /// the desktop core builds for a single-file recording
    /// (`recorder_dispatch.nim`: `-- elixir <program>` for `.ex`/`.exs`,
    /// `-- escript <program>` for `.erl`/`.hrl`); getting `escript` wrong
    /// would label every single-file Erlang recording "elixir".
    #[test]
    fn classifies_every_beam_launch_target() {
        for (command, language) in [
            ("mix", "elixir"),
            ("elixir", "elixir"),
            ("erl", "erlang"),
            ("rebar3", "erlang"),
            ("escript", "erlang"),
        ] {
            assert!(
                is_beam_target(command),
                "{command} must be recognised as a BEAM launch target"
            );
            assert_eq!(
                detect_target_language(command),
                language,
                "{command} must record {language}"
            );
        }
    }

    /// Absolute paths and Windows executable suffixes reach the recorder
    /// verbatim from the core: `elixirExe` / `escriptExe`
    /// (`codetracer/src/common/paths.nim`) are resolved with Nim's `findExe`,
    /// which returns a full path — and on Windows one ending in `.bat` or
    /// `.cmd`. Classifying by the raw file name would make a Windows
    /// `ct record foo.ex` fall through to the non-BEAM path and record
    /// nothing.
    #[test]
    fn classifies_beam_launch_targets_given_as_paths() {
        for command in [
            "/nix/store/abc-elixir-1.18.4/bin/elixir",
            "/usr/lib/erlang/bin/escript",
            "elixir.bat",
            "escript.cmd",
            "mix.exe",
        ] {
            assert!(
                is_beam_target(command),
                "{command} must be recognised as a BEAM launch target"
            );
        }
        assert_eq!(
            detect_target_language("/usr/lib/erlang/bin/escript"),
            "erlang"
        );
        assert_eq!(detect_target_language("escript.cmd"), "erlang");

        #[cfg(windows)]
        {
            assert!(is_beam_target(r"C:\Program Files\Elixir\bin\elixir.bat"));
            assert_eq!(
                detect_target_language(r"C:\Program Files\erl\bin\escript.exe"),
                "erlang"
            );
        }
    }

    #[test]
    fn non_beam_commands_stay_non_beam() {
        for command in ["sh", "bash", "python3", "node", "cargo"] {
            assert!(
                !is_beam_target(command),
                "{command} must not be treated as a BEAM launch target"
            );
        }
    }

    /// The runtime app must be compiled by the toolchain that will load it:
    /// `elixir`/`elixirc` and `erl`/`erlc` can be pinned to different OTP
    /// releases, and a newer `erlc`'s output will not load in an older
    /// emulator.
    #[test]
    fn picks_the_runtime_compiler_matching_the_launcher() {
        for command in ["mix", "elixir"] {
            assert!(
                matches!(
                    runtime_compiler_for_target(command),
                    RuntimeCompiler::Elixir
                ),
                "{command} must build the runtime app with the Elixir compiler"
            );
        }
        for command in ["erl", "rebar3", "escript", "sh"] {
            assert!(
                matches!(runtime_compiler_for_target(command), RuntimeCompiler::Erlc),
                "{command} must build the runtime app with erlc"
            );
        }
    }

    #[test]
    fn parses_target_command_after_separator() {
        let args = ["--out-dir", "/tmp/trace", "--", "erl", "-noshell"].map(String::from);

        let ParsedRecordCommand::Record(options) = parse_record_options(args.to_vec()).unwrap()
        else {
            panic!("expected record options");
        };
        assert_eq!(options.out_dir, std::path::PathBuf::from("/tmp/trace"));
        assert_eq!(options.target, vec!["erl", "-noshell"]);
    }

    #[test]
    fn parses_unambiguous_target_without_separator() {
        let args = ["--out-dir", "/tmp/trace", "mix", "run"].map(String::from);

        let ParsedRecordCommand::Record(options) = parse_record_options(args.to_vec()).unwrap()
        else {
            panic!("expected record options");
        };
        assert_eq!(options.target, vec!["mix", "run"]);
    }

    #[test]
    fn rejects_format_flag_as_unknown_argument() {
        let args = ["--format", "json", "--", "sh", "-c", "true"].map(String::from);

        let error = parse_record_options(args.to_vec()).unwrap_err();
        assert_eq!(error.code, "invalid_arguments");
        assert!(
            error.message.contains("--format"),
            "expected diagnostic to mention --format, got: {}",
            error.message
        );
    }

    #[test]
    fn rejects_record_args_without_target() {
        let args = ["--out-dir", "/tmp/trace"].map(String::from);

        let error = parse_record_options(args.to_vec()).unwrap_err();
        assert_eq!(error.code, "missing_target");
    }

    #[test]
    fn writer_fixture_parses_out_dir_only() {
        let options = parse_fixture_options(vec!["--out-dir".into(), "/tmp/trace".into()]).unwrap();

        assert_eq!(options.out_dir, std::path::PathBuf::from("/tmp/trace"));
    }

    /// A BEAM tool that cannot be started is reported by name. A bare
    /// "No such file or directory (os error 2)" names neither the program nor
    /// the PATH it was looked up in, and a recording that failed that way
    /// could not be traced back to a missing `erlc`.
    #[test]
    fn a_beam_tool_that_cannot_start_is_named_in_the_error() {
        let error = run_beam_tool("codetracer-no-such-beam-tool", &["-version"])
            .expect_err("a program that does not exist cannot start");
        let message = error.to_string();
        assert!(
            message.contains("codetracer-no-such-beam-tool"),
            "the error must name the program: {message}"
        );
        assert!(
            message.contains("PATH"),
            "the error must say where it was looked up: {message}"
        );
        assert_eq!(
            error.kind(),
            io::ErrorKind::NotFound,
            "the kind is preserved"
        );
    }

    /// The runtime build names the file it could not read or write.
    #[test]
    fn a_runtime_build_into_an_unusable_directory_names_the_path() {
        let scratch = std::env::temp_dir().join(format!("ct-beam-runtime-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).unwrap();
        // A FILE where the runtime's build directory has to go.
        let blocker = scratch.join("runtime");
        fs::write(&blocker, b"not a directory").unwrap();
        let error = compile_runtime_app_with(&scratch, RuntimeCompiler::Erlc)
            .expect_err("the build directory cannot be created under a file");
        let message = error.to_string();
        let _ = fs::remove_dir_all(&scratch);
        assert!(
            message.contains(
                &blocker
                    .join(RUNTIME_APP_NAME)
                    .join("ebin")
                    .display()
                    .to_string()
            ),
            "the error must name the directory it could not create: {message}"
        );
    }

    /// The `record` / `compile` / `instrument` command lines documented in
    /// `docs/cli.md`: every option, both spellings, and the diagnostics a
    /// malformed command line gets.
    mod command_line {
        use crate::{
            parse_bool_flag, parse_build_options, parse_record_options, parse_root_mfa,
            should_fall_back_to_legacy_alias, value_limit_env, BuildOptions, BuildParseResult,
            OverflowPolicy, ParsedRecordCommand, RecordOptions, RecorderDiagnostic, TracerBackend,
        };
        use std::path::PathBuf;

        fn strings(values: &[&str]) -> Vec<String> {
            values.iter().map(|value| value.to_string()).collect()
        }

        fn paths(values: &[&str]) -> Vec<PathBuf> {
            values.iter().map(PathBuf::from).collect()
        }

        fn record(values: &[&str]) -> RecordOptions {
            match parse_record_options(strings(values)) {
                Ok(ParsedRecordCommand::Record(options)) => *options,
                Ok(_) => panic!("{values:?} must parse as a recording"),
                Err(error) => panic!("{values:?} was rejected: {}", error.message),
            }
        }

        fn record_error(values: &[&str]) -> RecorderDiagnostic {
            match parse_record_options(strings(values)) {
                Ok(_) => panic!("{values:?} must be rejected"),
                Err(error) => error,
            }
        }

        fn build(values: &[&str]) -> BuildOptions {
            match parse_build_options(strings(values)) {
                Ok(BuildParseResult::Build(options)) => options,
                Ok(_) => panic!("{values:?} must parse as a build"),
                Err(error) => panic!("{values:?} was rejected: {}", error.message),
            }
        }

        fn build_error(values: &[&str]) -> RecorderDiagnostic {
            match parse_build_options(strings(values)) {
                Ok(_) => panic!("{values:?} must be rejected"),
                Err(error) => error,
            }
        }

        fn assert_invalid(error: &RecorderDiagnostic, mentions: &str) {
            assert_eq!(error.code, "invalid_arguments", "{}", error.message);
            assert!(
                error.message.contains(mentions),
                "the diagnostic must mention {mentions}: {}",
                error.message
            );
        }

        fn assert_all_record_options(options: &RecordOptions) {
            assert_eq!(options.out_dir, PathBuf::from("/tmp/ct-out"));
            assert_eq!(options.build_dir, Some(PathBuf::from("/tmp/ct-build")));
            assert_eq!(options.source_dirs, paths(&["src", "lib"]));
            assert_eq!(options.source_maps, paths(&["maps/one.json", "maps"]));
            assert_eq!(
                options.include_modules,
                strings(&["Elixir.MyApp.Server", "my_app_server"])
            );
            assert_eq!(
                options.exclude_modules,
                strings(&["Elixir.Logger.Config", "noisy"])
            );
            let root = options.root_mfa.as_ref().expect("--root-mfa is kept");
            assert_eq!(
                (root.module.as_str(), root.function.as_str(), root.arity),
                ("canonical_flow", "main", 2)
            );
            assert!(!options.capture_messages);
            assert_eq!(options.tracer_backend, TracerBackend::Native);
            assert_eq!(options.tracer_queue_limit, Some(16));
            assert_eq!(options.tracer_overflow_policy, Some(OverflowPolicy::Drop));
            assert_eq!(options.target, strings(&["erl", "-noshell"]));
        }

        #[test]
        fn record_accepts_every_documented_option_with_a_separate_value() {
            let options = record(&[
                "--out-dir",
                "/tmp/ct-out",
                "--build-dir",
                "/tmp/ct-build",
                "--source-dir",
                "src",
                "--source-dir",
                "lib",
                "--source-map",
                "maps/one.json",
                "--source-map",
                "maps",
                "--include-module",
                "Elixir.MyApp.Server",
                "--include-module",
                "my_app_server",
                "--exclude-module",
                "Elixir.Logger.Config",
                "--exclude-module",
                "noisy",
                "--root-mfa",
                "canonical_flow:main/2",
                "--capture-messages",
                "false",
                "--value-max-depth",
                "3",
                "--value-max-sequence-items",
                "4",
                "--value-max-binary-bytes",
                "5",
                "--value-max-map-pairs",
                "6",
                "--value-max-string-bytes",
                "7",
                "--tracer-backend",
                "native",
                "--tracer-queue-limit",
                "16",
                "--tracer-overflow-policy",
                "drop",
                "--",
                "erl",
                "-noshell",
            ]);
            assert_all_record_options(&options);
            let limits = &options.value_limits;
            assert_eq!(
                (
                    limits.max_depth,
                    limits.max_sequence_items,
                    limits.max_binary_bytes,
                    limits.max_map_pairs,
                    limits.max_string_bytes,
                ),
                (Some(3), Some(4), Some(5), Some(6), Some(7))
            );
        }

        #[test]
        fn record_accepts_the_equals_spelling_of_path_and_choice_options() {
            let options = record(&[
                "--out-dir=/tmp/ct-out",
                "--build-dir=/tmp/ct-build",
                "--source-dir=src",
                "--source-dir=lib",
                "--source-map=maps/one.json",
                "--source-map=maps",
                "--include-module=Elixir.MyApp.Server",
                "--include-module=my_app_server",
                "--exclude-module=Elixir.Logger.Config",
                "--exclude-module=noisy",
                "--root-mfa=canonical_flow:main/2",
                "--capture-messages=false",
                "--tracer-backend=native",
                "--tracer-queue-limit=16",
                "--tracer-overflow-policy=drop",
                "--",
                "erl",
                "-noshell",
            ]);
            assert_all_record_options(&options);
        }

        #[test]
        fn record_accepts_the_short_out_dir_flag_and_the_default_choices() {
            let options = record(&[
                "-o",
                "/tmp/ct-short",
                "--capture-messages",
                "on",
                "--",
                "sh",
            ]);
            assert_eq!(options.out_dir, PathBuf::from("/tmp/ct-short"));
            assert!(options.capture_messages);
            let options = record(&[
                "--tracer-backend",
                "process",
                "--tracer-overflow-policy",
                "block",
                "--",
                "sh",
            ]);
            assert_eq!(options.tracer_backend, TracerBackend::Process);
            assert_eq!(options.tracer_overflow_policy, Some(OverflowPolicy::Block));
            let options = record(&["--tracer-backend=process", "--", "sh"]);
            assert_eq!(options.tracer_backend, TracerBackend::Process);
        }

        #[test]
        fn record_options_that_take_a_value_reject_a_missing_value() {
            for flag in [
                "-o",
                "--out-dir",
                "--build-dir",
                "--source-dir",
                "--source-map",
                "--include-module",
                "--exclude-module",
                "--root-mfa",
                "--capture-messages",
                "--value-max-depth",
                "--value-max-sequence-items",
                "--value-max-binary-bytes",
                "--value-max-map-pairs",
                "--value-max-string-bytes",
                "--tracer-backend",
                "--tracer-queue-limit",
                "--tracer-overflow-policy",
            ] {
                assert_invalid(&record_error(&[flag]), flag);
            }
        }

        #[test]
        fn record_rejects_malformed_option_values() {
            for (args, mentions) in [
                (vec!["--capture-messages", "maybe", "--", "sh"], "maybe"),
                (vec!["--capture-messages=maybe", "--", "sh"], "maybe"),
                (
                    vec!["--value-max-depth", "-1", "--", "sh"],
                    "--value-max-depth",
                ),
                (
                    vec!["--value-max-sequence-items", "many", "--", "sh"],
                    "--value-max-sequence-items",
                ),
                (vec!["--tracer-backend", "threads", "--", "sh"], "threads"),
                (vec!["--tracer-backend=threads", "--", "sh"], "threads"),
                (
                    vec!["--tracer-overflow-policy", "spill", "--", "sh"],
                    "spill",
                ),
                (vec!["--tracer-overflow-policy=spill", "--", "sh"], "spill"),
                (vec!["--tracer-queue-limit", "lots", "--", "sh"], "lots"),
                (vec!["--tracer-queue-limit=lots", "--", "sh"], "lots"),
                (vec!["--tracer-queue-limit", "0", "--", "sh"], "> 0"),
                (vec!["--tracer-queue-limit=0", "--", "sh"], "> 0"),
                (
                    vec!["--root-mfa", "canonical_flow", "--", "sh"],
                    "canonical_flow",
                ),
                (vec!["--root-mfa=m:f/x", "--", "sh"], "m:f/x"),
                (vec!["--no-such-option", "--", "sh"], "--no-such-option"),
            ] {
                assert_invalid(&record_error(&args), mentions);
            }
        }

        #[test]
        fn record_help_and_version_are_recognised_before_the_target_only() {
            for flag in ["-h", "--help"] {
                assert!(matches!(
                    parse_record_options(strings(&["--out-dir", "/tmp/x", flag])),
                    Ok(ParsedRecordCommand::Help)
                ));
            }
            for flag in ["-V", "--version"] {
                assert!(matches!(
                    parse_record_options(strings(&[flag])),
                    Ok(ParsedRecordCommand::Version)
                ));
            }
            // After the separator they belong to the launch command.
            let options = record(&["--", "erl", "--help", "-V"]);
            assert_eq!(options.target, strings(&["erl", "--help", "-V"]));
        }

        #[test]
        fn record_target_starts_at_the_first_non_option_argument() {
            let options = record(&[
                "--source-dir",
                "src",
                "mix",
                "run",
                "--out-dir",
                "/tmp/ignored",
                "-e",
                "IO.puts(1)",
            ]);
            assert_eq!(options.source_dirs, paths(&["src"]));
            assert_eq!(
                options.target,
                strings(&[
                    "mix",
                    "run",
                    "--out-dir",
                    "/tmp/ignored",
                    "-e",
                    "IO.puts(1)"
                ])
            );
            assert_ne!(options.out_dir, PathBuf::from("/tmp/ignored"));
        }

        #[test]
        fn boolean_options_accept_the_documented_spellings_only() {
            for value in ["1", "true", "yes", "on"] {
                assert!(parse_bool_flag(value).unwrap(), "{value} means true");
            }
            for value in ["0", "false", "no", "off"] {
                assert!(!parse_bool_flag(value).unwrap(), "{value} means false");
            }
            for value in ["", "TRUE", "y", "2"] {
                assert_invalid(&parse_bool_flag(value).unwrap_err(), "expected boolean");
            }
        }

        #[test]
        fn root_mfa_is_module_colon_function_slash_arity() {
            let mfa = parse_root_mfa("my_app:'odd/name'/3").unwrap();
            assert_eq!(
                (mfa.module.as_str(), mfa.function.as_str(), mfa.arity),
                ("my_app", "'odd/name'", 3)
            );
            for value in ["my_app", "my_app:main", "my_app:main/one", "my_app:main/-1"] {
                assert_invalid(&parse_root_mfa(value).unwrap_err(), value);
            }
        }

        /// `--tracer-*` and `--capture-messages` reach the runtime session
        /// as its start options.
        #[test]
        fn tracer_settings_reach_the_runtime_session_options() {
            let runtime_options = |values: &[&str]| {
                let runtime = crate::RuntimeSession::prepare(&record(values)).unwrap();
                crate::erlang_runtime_options(&runtime)
            };
            let native = runtime_options(&[
                "--out-dir",
                "/tmp/ct-tracer-options",
                "--tracer-backend",
                "native",
                "--tracer-queue-limit",
                "8",
                "--tracer-overflow-policy",
                "drop",
                "--capture-messages",
                "false",
                "--",
                "sh",
            ]);
            for term in [
                "{tracer_backend,native}",
                "{queue_limit,8}",
                "{overflow_policy,drop}",
                "{capture_messages,false}",
            ] {
                assert!(native.contains(term), "{term} missing from {native}");
            }
            let process = runtime_options(&[
                "--out-dir",
                "/tmp/ct-tracer-options",
                "--tracer-backend",
                "process",
                "--tracer-overflow-policy",
                "block",
                "--",
                "sh",
            ]);
            for term in ["{tracer_backend,process}", "{overflow_policy,block}"] {
                assert!(process.contains(term), "{term} missing from {process}");
            }
            assert!(!process.contains("queue_limit"), "{process}");
        }

        /// The limits reach the term encoder through the environment
        /// variables `codetracer_value_encoder.erl` reads.
        #[test]
        fn value_limits_are_exported_under_the_encoder_environment_names() {
            let options = record(&[
                "--value-max-depth",
                "3",
                "--value-max-sequence-items",
                "4",
                "--value-max-binary-bytes",
                "5",
                "--value-max-map-pairs",
                "6",
                "--value-max-string-bytes",
                "7",
                "--",
                "sh",
            ]);
            let expected: Vec<(String, String)> = [
                ("CODETRACER_ELIXIR_VALUE_MAX_DEPTH", "3"),
                ("CODETRACER_ELIXIR_VALUE_MAX_SEQUENCE_ITEMS", "4"),
                ("CODETRACER_ELIXIR_VALUE_MAX_BINARY_BYTES", "5"),
                ("CODETRACER_ELIXIR_VALUE_MAX_MAP_PAIRS", "6"),
                ("CODETRACER_ELIXIR_VALUE_MAX_STRING_BYTES", "7"),
            ]
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
            assert_eq!(value_limit_env(&options.value_limits), expected);
            assert!(value_limit_env(&record(&["--", "sh"]).value_limits).is_empty());
        }

        #[test]
        fn build_accepts_every_option_in_both_spellings() {
            for args in [
                vec![
                    "--build-dir",
                    "/tmp/ct-build",
                    "--source-dir",
                    "src",
                    "--source-map",
                    "maps",
                    "--include-module",
                    "kept",
                    "--exclude-module",
                    "dropped",
                    "lib",
                ],
                vec![
                    "--build-dir=/tmp/ct-build",
                    "--source-dir=src",
                    "--source-map=maps",
                    "--include-module=kept",
                    "--exclude-module=dropped",
                    "lib",
                ],
            ] {
                let options = build(&args);
                assert_eq!(options.build_dir, PathBuf::from("/tmp/ct-build"));
                assert_eq!(options.source_dirs, paths(&["src", "lib"]), "{args:?}");
                assert_eq!(options.source_maps, paths(&["maps"]));
                assert_eq!(options.include_modules, strings(&["kept"]));
                assert_eq!(options.exclude_modules, strings(&["dropped"]));
                assert!(options.target_command.is_none());
            }
        }

        #[test]
        fn build_defaults_and_rejections() {
            assert_eq!(
                build(&["--source-dir", "src"]).build_dir,
                PathBuf::from("_codetracer")
                    .join("beam-recorder")
                    .join("standalone")
            );
            assert_invalid(&build_error(&[]), "--source-dir");
            assert_invalid(&build_error(&["--build-dir", "/tmp/b"]), "--source-dir");
            assert_invalid(
                &build_error(&["--source-dir", "src", "--", "erl"]),
                "do not execute target commands",
            );
            assert_invalid(&build_error(&["--source-dir", "src", "--bogus"]), "--bogus");
            for flag in [
                "--build-dir",
                "--source-dir",
                "--source-map",
                "--include-module",
                "--exclude-module",
            ] {
                assert_invalid(&build_error(&["--source-dir", "src", flag]), flag);
            }
            for flag in ["-h", "--help"] {
                assert!(matches!(
                    parse_build_options(strings(&[flag])),
                    Ok(BuildParseResult::Help)
                ));
            }
            for flag in ["-V", "--version"] {
                assert!(matches!(
                    parse_build_options(strings(&[flag])),
                    Ok(BuildParseResult::Version)
                ));
            }
        }

        /// `compile -- <command>` without build options is the legacy alias
        /// for `record`; a command line that names a build option is a
        /// build command line and keeps its own diagnostic.
        #[test]
        fn only_a_build_free_command_line_with_a_target_falls_back_to_record() {
            let invalid = RecorderDiagnostic::invalid_arguments("x");
            let fallback =
                |args: &[&str]| should_fall_back_to_legacy_alias(&strings(args), &invalid);
            assert!(fallback(&["--out-dir", "/tmp/t", "--", "erl"]));
            assert!(!fallback(&["--out-dir", "/tmp/t"]));
            for build_flag in [
                &["--source-dir", "src"][..],
                &["--source-dir=src"][..],
                &["--build-dir", "b"][..],
                &["--build-dir=b"][..],
            ] {
                let mut args = build_flag.to_vec();
                args.extend(["--", "erl"]);
                assert!(!fallback(&args), "{args:?} is a build command line");
            }
            assert!(!should_fall_back_to_legacy_alias(
                &strings(&["--", "erl"]),
                &RecorderDiagnostic::missing_target()
            ));
        }
    }

    /// `--include-module` / `--exclude-module` (`docs/module-filters.md`) and
    /// the source scan that finds the functions a recording traces.
    mod module_selection {
        use crate::{
            discover_trace_functions, erlang_module_name, filter_source_paths_for_modules,
            is_build_manifest, is_elixir_source, is_erlang_source, is_source_file,
            manifest_id_for_module, module_selected, project_relative_path, safe_filename,
            stable_id, trace_copy_path, BuildFilterError, ModuleSelection, TraceFunctionSpec,
        };
        use std::fs;
        use std::path::{Path, PathBuf};

        fn selection(include: &[&str], exclude: &[&str]) -> ModuleSelection {
            ModuleSelection {
                include_modules: include.iter().map(|value| value.to_string()).collect(),
                exclude_modules: exclude.iter().map(|value| value.to_string()).collect(),
            }
        }

        fn scratch_dir(label: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "ct-beam-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
            let path = dir.join(name);
            fs::write(&path, text).unwrap();
            path
        }

        fn filtered(
            paths: &[PathBuf],
            include: &[&str],
            exclude: &[&str],
        ) -> Result<Vec<PathBuf>, BuildFilterError> {
            filter_source_paths_for_modules(paths, &selection(include, exclude))
        }

        #[test]
        fn without_filters_every_module_is_recorded() {
            let all = selection(&[], &[]);
            for module in ["my_app_server", "Elixir.MyApp.Server", ""] {
                assert!(module_selected(module, &all), "{module} must be recorded");
            }
        }

        #[test]
        fn include_and_exclude_lists_name_modules_exactly() {
            let only_server = selection(&["Elixir.MyApp.Server", "my_app_server"], &[]);
            assert!(module_selected("Elixir.MyApp.Server", &only_server));
            assert!(module_selected("my_app_server", &only_server));
            for other in [
                "Elixir.MyApp",
                "Elixir.MyApp.Server.Worker",
                "my_app",
                "my_app_server_sup",
                "my_app_serve",
                "y_app_server",
            ] {
                assert!(
                    !module_selected(other, &only_server),
                    "{other} is not in the include list"
                );
            }

            let without_logger = selection(&[], &["Elixir.Logger.Config"]);
            assert!(!module_selected("Elixir.Logger.Config", &without_logger));
            assert!(module_selected("Elixir.Logger", &without_logger));
            assert!(module_selected(
                "Elixir.Logger.Config.Extra",
                &without_logger
            ));
        }

        #[test]
        fn an_excluded_module_stays_out_even_when_included() {
            let both = selection(&["my_app", "my_app_server"], &["my_app_server"]);
            assert!(module_selected("my_app", &both));
            assert!(!module_selected("my_app_server", &both));
        }

        #[test]
        fn source_filters_select_erlang_files_by_their_module_attribute() {
            let dir = scratch_dir("module-filter");
            let alpha = write(&dir, "alpha_file.erl", "%% alpha\n-module(alpha).\n");
            let beta = write(&dir, "b.erl", "  -module('beta').\n-export([]).\n");
            let notes = write(&dir, "notes.ex", "defmodule Notes do\nend\n");
            let paths = vec![alpha.clone(), beta.clone(), notes.clone()];

            let Ok(unfiltered) = filtered(&paths, &[], &[]) else {
                panic!("no filters keeps every source");
            };
            assert_eq!(unfiltered, paths);
            let Ok(included) = filtered(&paths, &["alpha"], &[]) else {
                panic!("alpha is a discovered module");
            };
            assert_eq!(included, vec![alpha.clone(), notes.clone()]);
            let Ok(excluded) = filtered(&paths, &[], &["alpha"]) else {
                panic!("beta remains after excluding alpha");
            };
            assert_eq!(excluded, vec![beta.clone(), notes.clone()]);

            match filtered(&paths, &["gamma"], &[]) {
                Err(BuildFilterError::Mismatch(detail)) => {
                    assert!(
                        detail.contains("gamma")
                            && detail.contains("alpha")
                            && detail.contains("beta"),
                        "the mismatch names the filter and what was discovered: {detail}"
                    );
                }
                _ => panic!("a filter that selects no Erlang module is an error"),
            }

            let headless = write(&dir, "headless.erl", "-export([]).\n");
            match filtered(std::slice::from_ref(&headless), &["alpha"], &[]) {
                Err(BuildFilterError::Io(error)) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
                    assert!(error.to_string().contains("headless.erl"), "{error}");
                }
                _ => panic!("an Erlang source without -module cannot be filtered"),
            }
            assert_eq!(erlang_module_name(&beta).unwrap(), "beta");
            fs::remove_dir_all(dir).unwrap();
        }

        fn summary(functions: &[TraceFunctionSpec]) -> Vec<(String, String, u32, i64)> {
            functions
                .iter()
                .map(|function| {
                    (
                        function.module.clone(),
                        function.function.clone(),
                        function.arity,
                        function.line,
                    )
                })
                .collect()
        }

        fn owned(rows: &[(&str, &str, u32, i64)]) -> Vec<(String, String, u32, i64)> {
            rows.iter()
                .map(|(module, function, arity, line)| {
                    (module.to_string(), function.to_string(), *arity, *line)
                })
                .collect()
        }

        #[test]
        fn erlang_function_clauses_are_discovered_with_their_arity_and_line() {
            let dir = scratch_dir("erlang-functions");
            let source = write(
                &dir,
                "shapes.erl",
                "-module(shapes).\n\
                 %% area() -> commented out.\n\
                 -export([zero/0, add/2, fact/1]).\n\
                 -spec add(integer(), integer()) -> integer().\n\
                 \n\
                 zero() -> 0.\n\
                 add(A, B) ->\n\
                 \x20   Fun = fun(X) -> X end,\n\
                 \x20   erlang:display(A),\n\
                 \x20   Fun(A + B).\n\
                 fact(0) -> 1;\n\
                 fact(N) -> N * fact(N - 1).\n\
                 'quoted'(X) -> X.\n",
            );
            let functions =
                discover_trace_functions(&dir, &[source.clone(), source.clone()], &[]).unwrap();
            assert_eq!(
                summary(&functions),
                owned(&[
                    ("shapes", "add", 2, 7),
                    ("shapes", "fact", 1, 11),
                    ("shapes", "fact", 1, 12),
                    ("shapes", "quoted", 1, 13),
                    ("shapes", "zero", 0, 6),
                ])
            );
            for function in &functions {
                assert_eq!(function.kind, "erlang");
                assert_eq!(function.manifest_id, manifest_id_for_module("shapes"));
                assert_ne!(function.location_id, function.clause_id);
            }
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn elixir_definitions_are_discovered_under_their_module() {
            let dir = scratch_dir("elixir-functions");
            let source = write(
                &dir,
                "math.ex",
                "def stray(a), do: a\n\
                 defmodule MyApp.Math do\n\
                 \x20 def add(a, b), do: a + b\n\
                 \x20 defp helper do\n\
                 \x20   :ok\n\
                 \x20 end\n\
                 \x20 def zero(), do: 0\n\
                 \x20 def save!(record), do: record\n\
                 end\n",
            );
            let ignored = write(&dir, "README.md", "def readme(a), do: a\n");
            let functions = discover_trace_functions(&dir, &[source, ignored], &[]).unwrap();
            assert_eq!(
                summary(&functions),
                owned(&[
                    ("Elixir.MyApp.Math", "add", 2, 3),
                    ("Elixir.MyApp.Math", "helper", 0, 4),
                    ("Elixir.MyApp.Math", "save!", 1, 8),
                    ("Elixir.MyApp.Math", "zero", 0, 7),
                ])
            );
            assert!(functions.iter().all(|function| function.kind == "elixir"));
            assert!(functions
                .iter()
                .all(|function| function.manifest_id == "beam-manifest-v1:Elixir.MyApp.Math"));
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn function_head_arity_counts_only_top_level_arguments() {
            // A comma or parenthesis inside a tuple, list, map, binary, macro
            // call, string, quoted atom or character literal does not
            // separate arguments: every clause keeps the arity of its
            // definition, the MFA the runtime patterns (docs/module-filters.md).
            let dir = scratch_dir("head-arity");
            let erlang = write(
                &dir,
                "heads.erl",
                "-module(heads).\n\
                 -define(WRAP(X), {wrapped, X}).\n\
                 area({square, Side}) -> Side * Side;\n\
                 area({rect, W, H}) -> W * H;\n\
                 area({circle, R}) when is_number(R) -> 3 * R * R.\n\
                 first([H, _ | _], {A, B}) -> {H, A, B}.\n\
                 lookup(#{key := K, default := D}, Map) -> maps:get(K, Map, D).\n\
                 split(<<Len:8, Body:Len/binary, Rest/binary>>, Acc) -> {Body, Rest, Acc}.\n\
                 unwrap(?WRAP(X), Y) -> {X, Y}.\n\
                 greet(\"Hello, \", Name) -> Name.\n\
                 close(')', Rest) -> Rest.\n\
                 delim($,) -> comma;\n\
                 delim($)) -> close_paren.\n\
                 tokens([$( | T], Depth) -> tokens(T, Depth + 1).\n",
            );
            let elixir = write(
                &dir,
                "heads.ex",
                "defmodule Heads do\n\
                 \x20 def area({:square, side}), do: side * side\n\
                 \x20 def lookup(%{key: k, default: d}, map), do: Map.get(map, k, d)\n\
                 \x20 def first([h, _ | _], {a, b}), do: {h, a, b}\n\
                 \x20 def split(<<len::8, body::binary-size(len), rest::binary>>, acc), do: acc\n\
                 \x20 def greet(\"Hello, \" <> name, greeting), do: {greeting, name}\n\
                 \x20 def close(:\")\", rest), do: rest\n\
                 \x20 def tokens([?( | rest], depth), do: tokens(rest, depth + 1)\n\
                 end\n",
            );
            let functions = discover_trace_functions(&dir, &[erlang, elixir], &[]).unwrap();
            assert_eq!(
                summary(&functions),
                owned(&[
                    ("Elixir.Heads", "area", 1, 2),
                    ("Elixir.Heads", "close", 2, 7),
                    ("Elixir.Heads", "first", 2, 4),
                    ("Elixir.Heads", "greet", 2, 6),
                    ("Elixir.Heads", "lookup", 2, 3),
                    ("Elixir.Heads", "split", 2, 5),
                    ("Elixir.Heads", "tokens", 2, 8),
                    ("heads", "area", 1, 3),
                    ("heads", "area", 1, 4),
                    ("heads", "area", 1, 5),
                    ("heads", "close", 2, 11),
                    ("heads", "delim", 1, 12),
                    ("heads", "delim", 1, 13),
                    ("heads", "first", 2, 6),
                    ("heads", "greet", 2, 10),
                    ("heads", "lookup", 2, 7),
                    ("heads", "split", 2, 8),
                    ("heads", "tokens", 2, 14),
                    ("heads", "unwrap", 2, 9),
                ])
            );
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn source_kinds_and_build_manifests_are_told_apart_by_file_name() {
            for name in ["lib/app.ex", "script.exs"] {
                assert!(is_elixir_source(Path::new(name)), "{name} is Elixir");
                assert!(!is_erlang_source(Path::new(name)), "{name} is not Erlang");
            }
            assert!(is_erlang_source(Path::new("src/app.erl")));
            for name in ["src/app.hrl", "src/app.beam", "README"] {
                assert!(!is_erlang_source(Path::new(name)), "{name} is not compiled");
                assert!(!is_elixir_source(Path::new(name)), "{name} is not Elixir");
            }
            for name in ["mix.exs", "/project/REBAR.CONFIG", "Makefile"] {
                assert!(
                    is_build_manifest(Path::new(name)),
                    "{name} is a build manifest"
                );
            }
            for name in [
                "main.exs",
                "src/app.erl",
                "rebar.config.script",
                "Makefile.am",
            ] {
                assert!(
                    !is_build_manifest(Path::new(name)),
                    "{name} is a program source"
                );
            }
        }

        #[test]
        fn sources_are_copied_under_files_relative_to_the_source_root() {
            let root = Path::new("/project");
            let source = Path::new("/project/src/app.erl");
            assert_eq!(project_relative_path(root, source), "src/app.erl");
            assert_eq!(trace_copy_path(root, source), "files/src/app.erl");
            assert_eq!(
                project_relative_path(root, Path::new("/elsewhere/app.erl")),
                "/elsewhere/app.erl"
            );
        }

        #[test]
        fn only_beam_source_files_are_scanned() {
            for name in ["a.ex", "a.exs", "a.erl", "a.hrl"] {
                assert!(is_source_file(Path::new(name)), "{name} is a BEAM source");
            }
            for name in ["a.beam", "a.md", "rebar.config", "mix.lock"] {
                assert!(
                    !is_source_file(Path::new(name)),
                    "{name} is not a BEAM source"
                );
            }
        }

        #[test]
        fn manifest_file_names_keep_module_names_readable() {
            assert_eq!(safe_filename("Elixir.MyApp.Server"), "Elixir.MyApp.Server");
            assert_eq!(safe_filename("my_app-1"), "my_app-1");
            assert_eq!(safe_filename("a/b c:d"), "a_b_c_d");
        }

        #[test]
        fn location_ids_are_stable_and_never_zero() {
            // 32-bit FNV-1a: ids written to manifests do not change between
            // recorder runs or releases.
            assert_eq!(stable_id(""), 0x811c_9dc5);
            assert_eq!(stable_id("a"), 0xe40c_292c);
            assert_eq!(stable_id("foobar"), 0xbf9c_f968);
            assert_ne!(stable_id("x:location:1"), stable_id("x:location:2"));
        }
    }

    /// How a launch command (`docs/launch-targets.md`) is classified and
    /// rewritten so that the recording session brackets the entry point.
    mod launch_command {
        use crate::{
            decode_hex, elixir_charlist, elixir_string, erlang_atom, erlang_string,
            erlang_string_list, erlang_string_vec, extract_erl_start_function, optional_u32_erlang,
            remove_erl_init_stop, remove_root_mfa_start, target_program_name, type_kind_from_name,
            RootMfa,
        };
        use codetracer_trace_types::TypeKind;
        use std::path::PathBuf;

        fn strings(values: &[&str]) -> Vec<String> {
            values.iter().map(|value| value.to_string()).collect()
        }

        #[test]
        fn launcher_names_drop_directories_and_windows_suffixes() {
            for (command, name) in [
                ("/usr/lib/erlang/bin/erl", "erl"),
                ("mix.bat", "mix"),
                ("ELIXIR.CMD", "ELIXIR"),
                ("escript.Exe", "escript"),
                ("rebar3", "rebar3"),
                // A bare suffix is a file name, not a suffix on an empty stem.
                (".exe", ".exe"),
                ("erl.sh", "erl.sh"),
            ] {
                assert_eq!(target_program_name(command), name, "{command}");
            }
        }

        #[test]
        fn erl_start_function_is_taken_from_the_first_non_init_s_flag() {
            let mut args = strings(&[
                "-noshell",
                "-s",
                "canonical_flow",
                "main",
                "-s",
                "init",
                "stop",
            ]);
            assert_eq!(
                extract_erl_start_function(&mut args),
                Some(("canonical_flow".to_string(), "main".to_string()))
            );
            assert_eq!(args, strings(&["-noshell", "-s", "init", "stop"]));

            // `-s Module` alone calls Module:start().
            let mut args = strings(&["-s", "canonical_flow", "-noshell"]);
            assert_eq!(
                extract_erl_start_function(&mut args),
                Some(("canonical_flow".to_string(), "start".to_string()))
            );
            assert_eq!(args, strings(&["-noshell"]));
            let mut args = strings(&["-s", "canonical_flow"]);
            assert_eq!(
                extract_erl_start_function(&mut args),
                Some(("canonical_flow".to_string(), "start".to_string()))
            );
            assert!(args.is_empty());

            let mut args = strings(&["-s", "init", "stop", "-s", "app", "run", "-extra", "x"]);
            assert_eq!(
                extract_erl_start_function(&mut args),
                Some(("app".to_string(), "run".to_string()))
            );
            assert_eq!(args, strings(&["-s", "init", "stop", "-extra", "x"]));

            for unchanged in [
                strings(&["-noshell", "-eval", "ok."]),
                strings(&["-s", "init", "stop"]),
                strings(&["-noshell", "-s"]),
            ] {
                let mut args = unchanged.clone();
                assert_eq!(extract_erl_start_function(&mut args), None);
                assert_eq!(args, unchanged);
            }
        }

        #[test]
        fn every_init_stop_is_removed_and_nothing_else() {
            let mut args = strings(&["-s", "init", "stop", "-noshell", "-s", "init", "stop"]);
            remove_erl_init_stop(&mut args);
            assert_eq!(args, strings(&["-noshell"]));
            let mut args = strings(&["-s", "init", "stop", "-s", "init", "stop"]);
            remove_erl_init_stop(&mut args);
            assert!(args.is_empty());
            for unchanged in [
                strings(&["-s", "init"]),
                strings(&["-s", "init", "restart"]),
                strings(&["-s", "app", "stop"]),
                strings(&["-x", "init", "stop"]),
                strings(&["-noshell", "-s", "init"]),
            ] {
                let mut args = unchanged.clone();
                remove_erl_init_stop(&mut args);
                assert_eq!(args, unchanged);
            }
        }

        #[test]
        fn the_root_mfa_start_flag_is_removed_once() {
            let root = RootMfa {
                module: "app".to_string(),
                function: "main".to_string(),
                arity: 0,
            };
            let mut args = strings(&["-noshell", "-s", "app", "main", "-s", "app", "other"]);
            remove_root_mfa_start(&mut args, &root);
            assert_eq!(args, strings(&["-noshell", "-s", "app", "other"]));
            let mut args = strings(&["-s", "app", "-noshell"]);
            remove_root_mfa_start(&mut args, &root);
            assert_eq!(args, strings(&["-noshell"]));
            let mut args = strings(&["-noshell", "-s", "app"]);
            remove_root_mfa_start(&mut args, &root);
            assert_eq!(args, strings(&["-noshell"]));
            for unchanged in [
                strings(&["-s", "other", "main"]),
                strings(&["-x", "app", "main"]),
                strings(&["-noshell", "-s"]),
            ] {
                let mut args = unchanged.clone();
                remove_root_mfa_start(&mut args, &root);
                assert_eq!(args, unchanged);
            }
        }

        #[test]
        fn generated_literals_quote_names_and_paths() {
            assert_eq!(erlang_atom("__info__"), "'__info__'");
            assert_eq!(erlang_atom(r"it's\here"), r"'it\'s\\here'");
            assert_eq!(erlang_string(r#"C:\a "b""#), r#""C:\\a \"b\"""#);
            assert_eq!(elixir_string(r#"C:\a "b""#), r#""C:\\a \"b\"""#);
            assert_eq!(elixir_charlist(r#"C:\a "b""#), r#"~c"C:\\a \"b\"""#);
            assert_eq!(optional_u32_erlang(Some(7)), "7");
            assert_eq!(optional_u32_erlang(None), "undefined");
            assert_eq!(
                erlang_string_list(&[PathBuf::from("/a/x.erl"), PathBuf::from(r#"b"c"#)]),
                r#"["/a/x.erl","b\"c"]"#
            );
            assert_eq!(erlang_string_list(&[]), "[]");
            assert_eq!(
                erlang_string_vec(&strings(&["m.json", r"C:\m.json"])),
                r#"["m.json","C:\\m.json"]"#
            );
            assert_eq!(erlang_string_vec(&[]), "[]");
        }

        #[test]
        fn big_integer_bytes_are_decoded_from_hex() {
            assert_eq!(decode_hex("").unwrap(), Vec::<u8>::new());
            assert_eq!(
                decode_hex("00ff10Ab").unwrap(),
                vec![0x00, 0xff, 0x10, 0xab]
            );
            assert!(decode_hex("abc").unwrap_err().contains("odd length"));
            assert!(decode_hex("zz").unwrap_err().contains("invalid hex byte"));
        }

        #[test]
        fn encoder_type_kinds_map_onto_trace_type_kinds() {
            for (name, kind) in [
                ("Seq", TypeKind::Seq),
                ("Set", TypeKind::Set),
                ("Array", TypeKind::Array),
                ("Struct", TypeKind::Struct),
                ("Int", TypeKind::Int),
                ("Float", TypeKind::Float),
                ("String", TypeKind::String),
                ("Char", TypeKind::Char),
                ("Bool", TypeKind::Bool),
                ("Ref", TypeKind::Ref),
                ("Raw", TypeKind::Raw),
                ("TableKind", TypeKind::TableKind),
                ("FunctionKind", TypeKind::FunctionKind),
                ("Tuple", TypeKind::Tuple),
                ("None", TypeKind::None),
                ("NonExpanded", TypeKind::NonExpanded),
                ("Error", TypeKind::Error),
                ("Any", TypeKind::Any),
            ] {
                assert_eq!(type_kind_from_name(name), Some(kind), "{name}");
            }
            for unknown in ["", "int", "Map", "Variant"] {
                assert_eq!(type_kind_from_name(unknown), None, "{unknown}");
            }
        }
    }
}
