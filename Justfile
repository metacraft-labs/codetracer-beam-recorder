set shell := ["bash", "-euo", "pipefail", "-c"]

build:
  if ! command -v cargo >/dev/null 2>&1 || ! command -v nimble >/dev/null 2>&1; then nix develop --command just build; else just build-native; fi

build-native:
  cargo build --locked
  cd rebar3_codetracer && rebar3 compile

test:
  if ! command -v cargo >/dev/null 2>&1 || ! command -v nimble >/dev/null 2>&1 || ! command -v jq >/dev/null 2>&1 || ! command -v elixir >/dev/null 2>&1 || ! command -v mix >/dev/null 2>&1 || ! command -v erl >/dev/null 2>&1 || ! command -v erlc >/dev/null 2>&1 || ! command -v rebar3 >/dev/null 2>&1 || ! command -v yq >/dev/null 2>&1; then nix develop --command just test; else just test-rust && just test-goldens && just test-elixir && just test-erlang && just verify-trace-format-dependency && just verify-ci-sibling-provisioning && just test-integration && just verify-elixir-fixture-generation-no-silent-skip && just verify-beam-fixture-generation-no-silent-skip && just verify-runtime-session-test-no-silent-skip && just verify-launch-targets-test-no-silent-skip && just verify-function-trace-test-no-silent-skip && just verify-message-trace-test-no-silent-skip && just verify-manifest-source-location-test-no-silent-skip && just verify-step-instrumentation-test-no-silent-skip && just verify-native-tracer-parity-test-no-silent-skip && just verify-native-tracer-ordering-test-no-silent-skip && just verify-native-tracer-overflow-test-no-silent-skip && just verify-native-tracer-bench-test-no-silent-skip && just verify-otp-fixture-matrix-test-no-silent-skip && just verify-plug-smoke-test-no-silent-skip && just verify-plug-requests-test-no-silent-skip && just verify-phoenix-requests-test-no-silent-skip && just verify-nested-requests-test-no-silent-skip && just verify-stress-event-volume-test-no-silent-skip && just verify-release-check-no-silent-skip && just verify-release-check-test-counts && just verify-hex-smoke-test && just verify-hex-package-channel; fi

t: test

test-rust:
  cargo test --locked

test-elixir:
  bash tests/fixtures/run-elixir-canonical-flow.sh

test-erlang:
  bash tests/fixtures/run-erlang-canonical-flow.sh

test-goldens:
  bash tests/verify-golden-contract.sh

# Per-test ExUnit budget for the live-BEAM integration suites, the same
# 600000 ms the repro.nim integration edges and the web-request suites'
# `@moduletag timeout:` use. Each test drives real recorder runs (the
# recorder compiles its Erlang runtime and the fixture, then records it),
# so its wall-clock scales with the CPU it gets: pinned to two cores
# shared with two busy-loop workers, single tests took up to 268 s
# (e2e_tail_recursion_semantics_preserved; 154 s for
# e2e_native_tracer_event_parity), and ExUnit's 60000 ms default killed
# correct tests as `ExUnit.TimeoutError`. The budget bounds a hung test; it is not an
# assertion, and a failed assertion still fails at once. `:ex_unit` is
# loaded first so the suite's own `ExUnit.start()` keeps the value, and a
# suite's `@moduletag timeout:` still overrides it.
exunit_timeout_prelude := "elixir -e 'Application.load(:ex_unit); Application.put_env(:ex_unit, :timeout, 600_000)' -r"

test-integration:
  cargo run --locked -- --help >/dev/null
  cargo run --locked -- --version | grep -F "$(grep -E '^version = "' Cargo.toml | head -n1 | cut -d '"' -f2)"
  trace_dir="$(mktemp -d "${TMPDIR:-/tmp}/codetracer-beam-recorder-cli.XXXXXX")"; set +e; cargo run --locked -- record --out-dir "$trace_dir" -- sh -c 'exit 7'; status="$?"; set -e; rm -rf "$trace_dir"; test "$status" -eq 7
  {{exunit_timeout_prelude}} tests/integration/ctfs_writer_bridge_test.exs
  {{exunit_timeout_prelude}} tests/integration/json_fallback_test.exs
  cargo build --locked
  {{exunit_timeout_prelude}} tests/integration/runtime_session_test.exs
  {{exunit_timeout_prelude}} tests/integration/launch_targets_test.exs
  {{exunit_timeout_prelude}} tests/integration/function_trace_test.exs
  {{exunit_timeout_prelude}} tests/integration/message_trace_test.exs
  {{exunit_timeout_prelude}} tests/integration/manifest_source_location_test.exs
  {{exunit_timeout_prelude}} tests/integration/step_instrumentation_test.exs
  {{exunit_timeout_prelude}} tests/integration/native_tracer_parity_test.exs
  {{exunit_timeout_prelude}} tests/integration/native_tracer_ordering_test.exs
  {{exunit_timeout_prelude}} tests/integration/native_tracer_overflow_test.exs
  {{exunit_timeout_prelude}} tests/integration/native_tracer_bench_test.exs
  {{exunit_timeout_prelude}} tests/integration/otp_fixture_matrix_test.exs
  {{exunit_timeout_prelude}} tests/integration/plug_smoke_test.exs
  just prepare-web-fixtures
  {{exunit_timeout_prelude}} tests/integration/plug_requests_test.exs
  {{exunit_timeout_prelude}} tests/integration/phoenix_requests_test.exs
  {{exunit_timeout_prelude}} tests/integration/nested_requests_test.exs
  {{exunit_timeout_prelude}} tests/integration/stress_event_volume_test.exs
  {{exunit_timeout_prelude}} tests/integration/deep_call_nesting_test.exs

verify-trace-format-dependency:
  bash tests/verify-trace-format-dependency.sh

# Every CI job that builds the crate takes the trace-format siblings at the
# revision repro.lock pins, through setup-dev-env / clone-siblings only.
verify-ci-sibling-provisioning:
  bash tests/verify-ci-sibling-provisioning.sh

# Every ecosystem-matrix leg in ci.yml evaluates, from flake.lock, to the
# OTP/Elixir pair it names. It needs nix and the network (it evaluates the
# locked nixpkgs), so it is neither in `just test`, whose repro.nim twin runs
# no nix, nor in `just lint`, the pre-commit hook: CI runs it in the lint job.
verify-ecosystem-matrix-toolchains:
  bash tests/verify-ecosystem-matrix-toolchains.sh

verify-elixir-fixture-generation-no-silent-skip:
  bash tests/verify-elixir-fixture-generation-no-silent-skip.sh

verify-beam-fixture-generation-no-silent-skip:
  bash tests/verify-beam-fixture-generation-no-silent-skip.sh

verify-runtime-session-test-no-silent-skip:
  bash tests/verify-runtime-session-test-no-silent-skip.sh

verify-launch-targets-test-no-silent-skip:
  bash tests/verify-launch-targets-test-no-silent-skip.sh

verify-function-trace-test-no-silent-skip:
  bash tests/verify-function-trace-test-no-silent-skip.sh

verify-message-trace-test-no-silent-skip:
  bash tests/verify-message-trace-test-no-silent-skip.sh

verify-manifest-source-location-test-no-silent-skip:
  bash tests/verify-manifest-source-location-test-no-silent-skip.sh

verify-step-instrumentation-test-no-silent-skip:
  bash tests/verify-step-instrumentation-test-no-silent-skip.sh

verify-native-tracer-parity-test-no-silent-skip:
  bash tests/verify-native-tracer-parity-test-no-silent-skip.sh

verify-native-tracer-ordering-test-no-silent-skip:
  bash tests/verify-native-tracer-ordering-test-no-silent-skip.sh

verify-native-tracer-overflow-test-no-silent-skip:
  bash tests/verify-native-tracer-overflow-test-no-silent-skip.sh

verify-native-tracer-bench-test-no-silent-skip:
  bash tests/verify-native-tracer-bench-test-no-silent-skip.sh

verify-otp-fixture-matrix-test-no-silent-skip:
  bash tests/verify-otp-fixture-matrix-test-no-silent-skip.sh

verify-plug-smoke-test-no-silent-skip:
  bash tests/verify-plug-smoke-test-no-silent-skip.sh

verify-plug-requests-test-no-silent-skip:
  bash tests/verify-plug-requests-test-no-silent-skip.sh

verify-phoenix-requests-test-no-silent-skip:
  bash tests/verify-phoenix-requests-test-no-silent-skip.sh

# RS-M8 follow-up: the nested-request suite must stay a real nesting test.
verify-nested-requests-test-no-silent-skip:
  bash tests/verify-nested-requests-test-no-silent-skip.sh

# RS-M8: fetch the real Plug/Cowboy and Phoenix packages the web demos are
# recorded against.  Separate from the suites so a Hex outage is reported as
# what it is instead of as a failing assertion.
prepare-web-fixtures:
  bash scripts/prepare-web-fixtures.sh

verify-stress-event-volume-test-no-silent-skip:
  bash tests/verify-stress-event-volume-test-no-silent-skip.sh

verify-release-check-no-silent-skip:
  bash tests/verify-release-check-no-silent-skip.sh

# release-check and the hex smoke test of launcher-integration.yml must each
# end with a TEST-COUNTS line, on success and on failure.
verify-release-check-test-counts:
  bash tests/verify-release-check-test-counts.sh

verify-hex-smoke-test:
  bash tests/verify-hex-smoke-test.sh

# build-package hex, verify-package hex and publish-hex.yml must build the Hex
# package mix.exs describes, and fail rather than report success when they
# cannot.
verify-hex-package-channel:
  bash tests/verify-hex-package-channel.sh

release-check:
  bash scripts/release-check.sh

# Refresh the committed M16 benchmark baseline. `just test` runs the same
# benchmark but writes its baseline to a scratch directory, so a test run
# never modifies a tracked file; this recipe is the one way to update
# benches/native_tracer_baseline.md, and its diff is committed on purpose.
update-bench-baseline:
  cargo build --locked
  CODETRACER_BEAM_BENCH_BASELINE_OUT="$PWD/benches/native_tracer_baseline.md" {{exunit_timeout_prelude}} tests/integration/native_tracer_bench_test.exs

# --- RS-M8: Request Panel demo + fixture ---

# Record a real Elixir web session and (unless CODETRACER_DEMO_RECORD_ONLY is
# set) open it in the GUI.  Invoked directly, or as the recording half of
# codetracer's `just demo-request-panel elixir`.
#
# FRAMEWORK is `plug` (Plug.Router on Cowboy) or `phoenix` (a real
# Phoenix.Endpoint, router and controllers).
demo-request-panel-elixir FRAMEWORK="plug":
  #!/usr/bin/env bash
  set -euo pipefail
  demo_dir="${CODETRACER_DEMO_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/codetracer/demos/request-panel-elixir}"
  echo "=== RS-M8 Request Panel demo — elixir/{{FRAMEWORK}} ==="
  case "{{FRAMEWORK}}" in
    plug) fixture=test-programs/elixir/plug_web; entry='PlugWeb.main()' ;;
    phoenix) fixture=test-programs/elixir/phoenix_web; entry='PhoenixWeb.main()' ;;
    *) echo "ERROR: unknown framework '{{FRAMEWORK}}' (plug|phoenix)" >&2; exit 1 ;;
  esac
  just build
  just prepare-web-fixtures
  (cd "$fixture" && MIX_ENV=test mix compile)
  rm -rf "$demo_dir"
  mkdir -p "$demo_dir"
  (cd "$fixture" && MIX_ENV=test "$(pwd)/../../../target/debug/codetracer-beam-recorder" \
      record --out-dir "$demo_dir" -- mix run --no-compile -e "$entry")
  # The spans are printed through the canonical Nim reader, so a failure to
  # record stays distinguishable from a failure to display.
  ./target/debug/codetracer-beam-recorder read-spans --bundle "$demo_dir"
  echo "[demo] recorded session in $demo_dir"
  if [ -n "${CODETRACER_DEMO_RECORD_ONLY:-}" ]; then
    exit 0
  fi
  if command -v ct >/dev/null 2>&1; then
    echo "[demo] launching the GUI; the REQUESTS panel docks itself once the"
    echo "[demo] first delta arrives (bottom edge strip if you close it)."
    exec ct replay -t "$demo_dir"
  fi
  echo "[demo] no 'ct' on PATH — open it by hand with:"
  echo "         ct replay -t $demo_dir"
  echo "[demo] (or run this through codetracer's recipe, which supplies ct:"
  echo "         direnv exec ../codetracer just demo-request-panel elixir)"

# Record the checked-in ViewModel-test fixture into OUT.
#
# OUT ends up holding the single `.ct` container under the name the codetracer
# test expects, so the fixture path is stable across machines.
record-request-panel-fixture OUT FRAMEWORK="plug":
  #!/usr/bin/env bash
  set -euo pipefail
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  CODETRACER_DEMO_DIR="$tmp" CODETRACER_DEMO_RECORD_ONLY=1 \
    just demo-request-panel-elixir {{FRAMEWORK}}
  rm -rf "{{OUT}}"
  mkdir -p "{{OUT}}"
  cp "$(ls "$tmp"/*.ct | head -n1)" "{{OUT}}/app.ct"
  echo "[fixture] wrote {{OUT}}/app.ct"

lint:
  if ! command -v cargo >/dev/null 2>&1 || ! command -v nimble >/dev/null 2>&1 || ! command -v nixfmt >/dev/null 2>&1 || ! command -v shellcheck >/dev/null 2>&1 || ! command -v yq >/dev/null 2>&1; then nix develop --command just lint; else just lint-nix && just lint-rust && just lint-shell && just verify-repo-requirements && just verify-trace-format-dependency && just verify-ci-sibling-provisioning; fi

lint-nix:
  nixfmt --check flake.nix

lint-rust:
  cargo fmt --check
  cargo clippy --locked --all-targets -- -D warnings

lint-shell:
  shellcheck tests/verify-repo-requirements.sh tests/verify-golden-contract.sh tests/verify-trace-format-dependency.sh tests/verify-ci-sibling-provisioning.sh tests/verify-ecosystem-matrix-toolchains.sh tests/verify-elixir-fixture-generation-no-silent-skip.sh tests/verify-beam-fixture-generation-no-silent-skip.sh tests/verify-runtime-session-test-no-silent-skip.sh tests/verify-launch-targets-test-no-silent-skip.sh tests/verify-function-trace-test-no-silent-skip.sh tests/verify-message-trace-test-no-silent-skip.sh tests/verify-manifest-source-location-test-no-silent-skip.sh tests/verify-step-instrumentation-test-no-silent-skip.sh tests/verify-native-tracer-parity-test-no-silent-skip.sh tests/verify-native-tracer-ordering-test-no-silent-skip.sh tests/verify-native-tracer-overflow-test-no-silent-skip.sh tests/verify-native-tracer-bench-test-no-silent-skip.sh tests/verify-otp-fixture-matrix-test-no-silent-skip.sh tests/verify-plug-smoke-test-no-silent-skip.sh tests/verify-plug-requests-test-no-silent-skip.sh tests/verify-phoenix-requests-test-no-silent-skip.sh tests/verify-nested-requests-test-no-silent-skip.sh tests/verify-stress-event-volume-test-no-silent-skip.sh tests/verify-release-check-no-silent-skip.sh tests/verify-release-check-test-counts.sh tests/verify-hex-smoke-test.sh tests/verify-hex-package-channel.sh tests/fixtures/*.sh scripts/*.sh

verify-repo-requirements:
  bash tests/verify-repo-requirements.sh

format:
  if ! command -v cargo >/dev/null 2>&1 || ! command -v nixfmt >/dev/null 2>&1 || ! command -v shfmt >/dev/null 2>&1; then nix develop --command just format; else just format-nix && just format-rust && just format-shell; fi

fmt: format

format-nix:
  nixfmt flake.nix

format-rust:
  cargo fmt

format-shell:
  shfmt -w tests/verify-repo-requirements.sh tests/verify-golden-contract.sh tests/verify-trace-format-dependency.sh tests/verify-ci-sibling-provisioning.sh tests/verify-ecosystem-matrix-toolchains.sh tests/verify-elixir-fixture-generation-no-silent-skip.sh tests/verify-beam-fixture-generation-no-silent-skip.sh tests/verify-runtime-session-test-no-silent-skip.sh tests/verify-launch-targets-test-no-silent-skip.sh tests/verify-function-trace-test-no-silent-skip.sh tests/verify-message-trace-test-no-silent-skip.sh tests/verify-manifest-source-location-test-no-silent-skip.sh tests/verify-step-instrumentation-test-no-silent-skip.sh tests/verify-native-tracer-parity-test-no-silent-skip.sh tests/verify-native-tracer-ordering-test-no-silent-skip.sh tests/verify-native-tracer-overflow-test-no-silent-skip.sh tests/verify-native-tracer-bench-test-no-silent-skip.sh tests/verify-otp-fixture-matrix-test-no-silent-skip.sh tests/verify-plug-smoke-test-no-silent-skip.sh tests/verify-plug-requests-test-no-silent-skip.sh tests/verify-phoenix-requests-test-no-silent-skip.sh tests/verify-nested-requests-test-no-silent-skip.sh tests/verify-stress-event-volume-test-no-silent-skip.sh tests/verify-release-check-no-silent-skip.sh tests/verify-release-check-test-counts.sh tests/verify-hex-smoke-test.sh tests/verify-hex-package-channel.sh tests/fixtures/*.sh scripts/*.sh

test-integration-fixture:
  just test-integration

bench:
  cargo build --release --locked
  target/release/codetracer-beam-recorder --version >/dev/null

bump-version new_version:
  #!/usr/bin/env python3
  import pathlib, re, subprocess
  raw = "{{new_version}}"
  cargo = pathlib.Path("Cargo.toml")
  cur_match = re.search(r'^version\s*=\s*"(\d+\.\d+\.\d+)"', cargo.read_text(), re.MULTILINE)
  cur = cur_match.group(1) if cur_match else "0.1.0"
  if re.match(r'^\d+\.\d+\.\d+$', raw):
      new = raw
  else:
      a, b, p = map(int, cur.split("."))
      if raw == "major": new = f"{a+1}.0.0"
      elif raw == "minor": new = f"{a}.{b+1}.0"
      elif raw == "patch": new = f"{a}.{b}.{p+1}"
      else: raise SystemExit(f"unknown bump component: {raw!r}")
  text = cargo.read_text()
  text = re.sub(r'(^version\s*=\s*")\d+\.\d+\.\d+(")', rf'\g<1>{new}\g<2>', text, count=1, flags=re.MULTILINE)
  cargo.write_text(text)
  print(f"Cargo.toml: {cur} -> {new}")
  # Refresh Cargo.lock; allow failure for offline runs.
  try:
      subprocess.run(["cargo", "update", "--workspace"], check=False)
  except FileNotFoundError:
      print("(cargo not on PATH; skipping cargo update)")

# --- M13: Packaging UX Standardization ---
# Implements Repo-Requirements.md §2.5 packaging UX for the BEAM
# language-ecosystem recorder. Single channel: hex.

# Build a release artifact for the given channel.
# Supported channels: hex
build-package channel:
  #!/usr/bin/env bash
  set -euo pipefail
  case "{{channel}}" in
      hex)
          # The codetracer_beam_recorder Hex package is the Mix project at the
          # repository root. It holds sources only (`package: files:` in
          # mix.exs), so nothing is compiled first, and `mix hex.build` writes
          # <package>-<version>.tar next to mix.exs.
          if [ ! -f mix.exs ]; then
              echo "::error::[build-package hex] mix.exs not found at the repository root; it defines the Hex package, so there is nothing to build." >&2
              exit 1
          fi
          if ! command -v mix >/dev/null 2>&1; then
              echo "::error::[build-package hex] mix is not on PATH; run this from the dev shell (nix develop)." >&2
              exit 1
          fi
          if ! mix hex.build; then
              echo "::error::[build-package hex] mix hex.build failed; see its output above (Hex installs with 'mix local.hex --force')." >&2
              exit 1
          fi
          ;;
      *)
          echo "::error::unknown channel '{{channel}}'. BEAM recorder only supports 'hex'." >&2
          exit 1
          ;;
  esac

# Verify the artifact produced by `build-package <channel>`: for hex,
# `mix hex.build` must succeed and print no warning. Strict by default: when
# the check cannot run (no mix, no Hex) it fails, and CT_VERIFY_STRICT=0 turns
# that into a SKIP line. OK is printed only after mix hex.build ran cleanly.
verify-package channel:
  #!/usr/bin/env python3
  import os, re, shutil, subprocess, sys, tempfile
  from pathlib import Path
  ch = "{{channel}}"
  strict = os.environ.get("CT_VERIFY_STRICT", "1") != "0"
  def fail(message):
      print(f"::error::[verify] {message}", file=sys.stderr)
      sys.exit(1)
  def cannot_run(message):
      if strict:
          fail(f"{message}; CT_VERIFY_STRICT=0 skips this check")
      print(f"[verify] SKIP: {message}; the hex package was not verified")
      sys.exit(0)
  if ch != "hex":
      print(f"::error::unknown channel {ch!r}; BEAM recorder only supports 'hex'")
      sys.exit(1)
  # The package is the Mix project at the repository root. Without mix.exs
  # there is no package: that fails, whatever CT_VERIFY_STRICT says.
  if not Path("mix.exs").is_file():
      fail("mix.exs not found at the repository root; it defines the Hex package")
  mix = shutil.which("mix")
  if mix is None:
      cannot_run("mix is not on PATH")
  # +fnu: under a non-UTF-8 locale Elixir warns about the VM's file name
  # encoding, which says nothing about the package.
  env = dict(os.environ)
  env["ELIXIR_ERL_OPTIONS"] = (env.get("ELIXIR_ERL_OPTIONS", "") + " +fnu").strip()
  run = dict(env=env, stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8", errors="replace")
  with tempfile.TemporaryDirectory() as tmp:
      # Asked outside the project, so that only the Hex archive decides.
      if subprocess.run([mix, "help", "hex.build"], cwd=tmp, **run).returncode != 0:
          cannot_run("mix has no hex.build task (install Hex with 'mix local.hex --force')")
      try:
          build = subprocess.run([mix, "hex.build", "--unpack", "--output", os.path.join(tmp, "package")], check=True, **run)
      except subprocess.CalledProcessError as error:
          sys.stdout.write(error.stdout)
          sys.stderr.write(error.stderr)
          fail(f"mix hex.build exited {error.returncode}")
  sys.stdout.write(build.stdout)
  sys.stderr.write(build.stderr)
  # Hex prints its warnings in yellow; Elixir and Mix start theirs with
  # "warning:".
  output = build.stdout + build.stderr
  ansi = re.compile(r"\x1b\[[0-9;]*m")
  warnings = [ansi.sub("", w).strip() for w in re.findall(r"\x1b\[33m(.*?)(?:\x1b\[0m|\Z)", output, re.S)]
  warnings += [ansi.sub("", line).strip() for line in output.splitlines()
               if "\x1b[33m" not in line and re.match(r"\s*warning:", ansi.sub("", line))]
  if warnings:
      fail("mix hex.build reported %d warning(s): %s" % (len(warnings), " | ".join(w.splitlines()[0] for w in warnings if w)))
  print("[verify] hex build OK")

# Per-channel shortcut.
build-hex:
  just build-package hex

verify-hex:
  just verify-package hex

# Entering the dev shell from another git repository must write nothing there.
# Runs `nix develop`, so it is not part of the in-shell test recipes.
test-dev-shell:
    bash tests/test_dev_shell_writes_nothing_elsewhere.sh
