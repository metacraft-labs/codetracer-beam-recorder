#!/usr/bin/env bash
set -euo pipefail

# Regression test for scripts/hex-smoke-test.sh, the check that the
# `hex bundling smoke-test` job of .github/workflows/launcher-integration.yml
# runs on the bundled Hex package the launcher builds from this recorder.
# The script must count its checks and end with exactly one counter line
#
#   TEST-COUNTS: executed=N passed=N failed=N skipped=N
#
# on success and on failure, so CI's test audit can count what the green job
# asserted. Before this test the job's step was inline YAML that printed only
# `ct --version` (codetracer-pm issue
# 2026-11-26-beam-recorder-hex-smoke-and-release-check-print-no-test-counts.md).
#
# Fixtures, justified: the real package needs the launcher sibling, Nim, Zig
# and `mix hex.build`, which the CI job provides and `just test` does not.
# This test builds small archives in the Hex package tarball layout instead
# (https://github.com/hexpm/specifications/blob/main/package_tarball.md),
# with a shell `ct` standing in for the launcher binary, so that each check
# can be made to fail on its own. The real package is exercised by the CI job
# itself, which runs the same script.

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
script="$repo_root/scripts/hex-smoke-test.sh"
workflow="$repo_root/.github/workflows/launcher-integration.yml"
counts_re='^TEST-COUNTS: executed=([0-9]+) passed=([0-9]+) failed=([0-9]+) skipped=([0-9]+)$'

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

[[ -f "$script" ]] || fail "scripts/hex-smoke-test.sh is missing"

# The workflow must run this script rather than an inline copy of its checks.
grep -Eq 'bash "\$\{?GITHUB_WORKSPACE\}?/scripts/hex-smoke-test\.sh"' "$workflow" ||
  fail "launcher-integration.yml does not run scripts/hex-smoke-test.sh"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# A small recorder source tree to vendor.
recorder="$work/recorder-src"
mkdir -p "$recorder/codetracer_beam_recorder"
printf 'defmodule CodetracerBeamRecorder do\nend\n' \
  >"$recorder/codetracer_beam_recorder/recorder.ex"

# Prints a case's log to stderr with its counter line defused, for the reason
# given at the end of run_case.
show_log() {
  sed 's/TEST-COUNTS:/(case counter)/' "$1" >&2
}

# make_package <name> <ct-version-output> [omit-contents|recorder-drift|crash-after-version]
make_package() {
  local name="$1" version_out="$2" mode="${3:-}"
  local dir="$work/$name"
  mkdir -p "$dir/payload/priv" "$dir/outer"
  printf '#!/usr/bin/env bash\necho "%s"\n' "$version_out" >"$dir/payload/priv/ct"
  if [[ "$mode" == crash-after-version ]]; then
    printf 'exit 3\n' >>"$dir/payload/priv/ct"
  fi
  chmod +x "$dir/payload/priv/ct"
  cp -R "$recorder" "$dir/payload/priv/recorder"
  if [[ "$mode" == recorder-drift ]]; then
    printf '# drift\n' >>"$dir/payload/priv/recorder/codetracer_beam_recorder/recorder.ex"
  fi
  printf '3' >"$dir/outer/VERSION"
  printf '{<<"name">>,<<"codetracer">>}.\n' >"$dir/outer/metadata.config"
  printf '0000\n' >"$dir/outer/CHECKSUM"
  local members=(VERSION metadata.config CHECKSUM)
  if [[ "$mode" != omit-contents ]]; then
    tar -czf "$dir/outer/contents.tar.gz" -C "$dir/payload" priv
    members+=(contents.tar.gz)
  fi
  tar -cf "$dir/package.tar" -C "$dir/outer" "${members[@]}"
  printf '%s\n' "$dir/package.tar"
}

# run_case <label> <want-exit:0|1> <want-failed> <package>
run_case() {
  local label="$1" want_exit="$2" want_failed="$3" pkg="$4"
  local log="$work/$label.log" rc=0
  bash "$script" "$pkg" "$recorder" >"$log" 2>&1 || rc=$?
  if [[ "$want_exit" == 0 && "$rc" != 0 ]] || [[ "$want_exit" == 1 && "$rc" == 0 ]]; then
    show_log "$log"
    fail "$label: exit status $rc, want $([[ $want_exit == 0 ]] && echo 0 || echo non-zero)"
  fi
  local lines
  lines="$(grep -c '^TEST-COUNTS:' "$log" || true)"
  [[ "$lines" == 1 ]] || fail "$label: expected exactly one TEST-COUNTS line, found $lines"
  local line
  line="$(grep '^TEST-COUNTS:' "$log")"
  [[ "$line" =~ $counts_re ]] || fail "$label: malformed counter line: $line"
  [[ "$(tail -n1 "$log")" == "$line" ]] || fail "$label: TEST-COUNTS is not the last line"
  local executed="${BASH_REMATCH[1]}" passed="${BASH_REMATCH[2]}"
  local failed="${BASH_REMATCH[3]}" skipped="${BASH_REMATCH[4]}"
  [[ "$failed" == "$want_failed" && "$skipped" == 0 ]] ||
    fail "$label: failed=$failed skipped=$skipped, want failed=$want_failed skipped=0"
  [[ "$executed" == $((passed + failed)) ]] ||
    fail "$label: executed=$executed is not passed+failed ($passed+$failed)"
  local pass_lines fail_lines
  pass_lines="$(grep -c '^PASS:' "$log" || true)"
  fail_lines="$(grep -c '^FAIL:' "$log" || true)"
  [[ "$passed" == "$pass_lines" && "$failed" == "$fail_lines" ]] ||
    fail "$label: counts $passed/$failed but the log has $pass_lines PASS / $fail_lines FAIL lines"
  # Every case runs every check, so `executed` is the same in all of them.
  if [[ -z "${all_checks:-}" ]]; then
    all_checks="$executed"
  fi
  [[ "$executed" == "$all_checks" ]] ||
    fail "$label: executed=$executed, other cases executed $all_checks checks"
  # Not "$line": CI's test audit adds up every TEST-COUNTS line in a job's
  # log, so echoing a case's line would report that case's provoked failures
  # as failures of the `just test` job that runs this file.
  printf 'PASS: hex smoke %s: executed=%s passed=%s failed=%s skipped=%s\n' \
    "$label" "$executed" "$passed" "$failed" "$skipped"
}

run_case good 0 0 "$(make_package good 'ct 0.1.0')"
run_case bad-version 1 1 "$(make_package bad-version 'launcher 0.1.0')"
run_case version-then-crash 1 1 "$(make_package version-then-crash 'ct 0.1.0' crash-after-version)"
run_case recorder-drift 1 1 "$(make_package recorder-drift 'ct 0.1.0' recorder-drift)"
# Without contents.tar.gz no check can pass: the archive layout, the
# extraction, the binary, its version and the vendored tree all fail.
run_case no-contents 1 "$all_checks" "$(make_package no-contents 'ct 0.1.0' omit-contents)"

[[ "$all_checks" -ge 5 ]] || fail "hex smoke test runs only $all_checks checks, want at least 5"

# Usage errors are not test results: no counter line, exit 2.
rc=0
bash "$script" >"$work/usage.log" 2>&1 || rc=$?
[[ "$rc" == 2 ]] || fail "missing arguments: exit $rc, want 2"
! grep -q '^TEST-COUNTS:' "$work/usage.log" || fail "a usage error printed a TEST-COUNTS line"

printf 'PASS: verify_hex_smoke_test\n'
