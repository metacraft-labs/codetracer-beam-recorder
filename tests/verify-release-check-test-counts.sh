#!/usr/bin/env bash
set -euo pipefail

# Regression test: `just release-check` (scripts/release-check.sh) must end
# with exactly one counter line
#
#   TEST-COUNTS: executed=N passed=N failed=N skipped=N
#
# whether it passes or fails, so CI's test audit can count what the green
# `release-check` job of .github/workflows/ci.yml asserted. Before this test
# the script ended with "OK: all release-check assertions held" and no count
# (codetracer-pm issue
# 2026-11-26-beam-recorder-hex-smoke-and-release-check-print-no-test-counts.md).
#
# Case 1 runs the real script on this checkout and requires executed == passed
# == the number of `OK:` lines it printed == the number of `ok` calls in its
# source (the script has no loops, and its one `case` holds one `ok`, so a
# full pass runs every call once).
#
# Cases 2 and 3 run the script on a scratch copy of the release metadata, so
# a failure can be provoked without touching the checkout:
#   2. a mix.exs version that disagrees with Cargo.toml, which `fail` reports;
#   3. a `cargo` that exits 1. This is the one stub in the file, justified:
#      it is fault injection, the only way to make the script die through
#      `set -e` / `pipefail` instead of through `fail`, and the counter line
#      must be printed on that path too.
#
# Needs cargo on PATH for case 1 (run inside the dev shell, as `just test`
# does).

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
script="$repo_root/scripts/release-check.sh"
counts_re='^TEST-COUNTS: executed=([0-9]+) passed=([0-9]+) failed=([0-9]+) skipped=([0-9]+)$'

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

# Prints a run's log to stderr with its counter line defused: CI's test audit
# adds up every TEST-COUNTS line in a job's log, so a provoked run's line
# printed here would be counted against the `just test` job that runs this
# file.
show_log() {
  sed 's/TEST-COUNTS:/(run counter)/' "$1" >&2
}

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# Reads the single TEST-COUNTS line of a log into the globals executed,
# passed, failed and skipped.
read_counts() {
  local log="$1" lines
  lines="$(grep -c '^TEST-COUNTS:' "$log" || true)"
  [[ "$lines" == 1 ]] ||
    fail "$log: expected exactly one TEST-COUNTS line, found $lines"
  local line
  line="$(grep '^TEST-COUNTS:' "$log")"
  [[ "$line" =~ $counts_re ]] || fail "$log: malformed counter line: $line"
  executed="${BASH_REMATCH[1]}"
  passed="${BASH_REMATCH[2]}"
  failed="${BASH_REMATCH[3]}"
  skipped="${BASH_REMATCH[4]}"
  [[ "$(tail -n1 "$log")" == "$line" ]] ||
    fail "$log: the TEST-COUNTS line must be the last line"
}

# ---------- 1. passing run on this checkout ----------
log="$work/pass.log"
if ! bash "$script" >"$log" 2>&1; then
  show_log "$log"
  fail "release-check failed on the checkout"
fi
read_counts "$log"
ok_lines="$(grep -c '^OK:' "$log" || true)"
# A call starts a line or follows a `case` pattern (`1.*) ok "..." ;;`).
ok_calls="$(grep -cE '(^|\))[[:space:]]*ok "' "$script" || true)"
[[ "$failed" == 0 && "$skipped" == 0 ]] ||
  fail "passing run reported failed=$failed skipped=$skipped"
[[ "$executed" -gt 0 ]] || fail "passing run reported executed=0"
[[ "$executed" == "$passed" ]] ||
  fail "passing run: executed=$executed but passed=$passed"
[[ "$passed" == "$ok_lines" ]] ||
  fail "passing run: passed=$passed but the log has $ok_lines OK: lines"
[[ "$passed" == "$ok_calls" ]] ||
  fail "passing run: passed=$passed but the script makes $ok_calls ok calls"
printf 'PASS: release-check passing run counts %s assertions\n' "$passed"

# ---------- scratch copy of the release metadata ----------
make_tree() {
  local dst="$1"
  mkdir -p "$dst/scripts" "$dst/rebar3_codetracer/src"
  cp "$repo_root/Cargo.toml" "$repo_root/mix.exs" "$repo_root/CHANGELOG.md" \
    "$repo_root/LICENSE" "$dst/"
  cp "$repo_root/rebar3_codetracer/src/rebar3_codetracer.app.src" \
    "$dst/rebar3_codetracer/src/"
  cp "$script" "$dst/scripts/release-check.sh"
}

# ---------- 2. a failed assertion ----------
tree="$work/mismatch"
make_tree "$tree"
sed -i -E 's/^([[:space:]]*@version[[:space:]]+")[^"]+"/\199.99.99"/' "$tree/mix.exs"
grep -q '@version "99.99.99"' "$tree/mix.exs" || fail "could not rewrite mix.exs @version"
log="$work/mismatch.log"
if bash "$tree/scripts/release-check.sh" >"$log" 2>&1; then
  fail "release-check passed with a mismatched mix.exs version"
fi
grep -q 'mix.exs version (99.99.99) does not match' "$log" ||
  fail "mismatch run did not fail on the mix.exs version: $(show_log "$log" 2>&1)"
read_counts "$log"
ok_lines="$(grep -c '^OK:' "$log" || true)"
[[ "$failed" == 1 && "$skipped" == 0 ]] ||
  fail "mismatch run reported failed=$failed skipped=$skipped, want 1 and 0"
[[ "$passed" == "$ok_lines" && "$executed" == $((passed + 1)) ]] ||
  fail "mismatch run: executed=$executed passed=$passed with $ok_lines OK: lines"
printf 'PASS: release-check failed assertion counts failed=1 after %s passed\n' "$passed"

# ---------- 3. an abort outside `fail` ----------
tree="$work/abort"
make_tree "$tree"
mkdir -p "$work/bin"
printf '#!/usr/bin/env bash\necho "injected cargo failure" >&2\nexit 1\n' >"$work/bin/cargo"
chmod +x "$work/bin/cargo"
log="$work/abort.log"
if PATH="$work/bin:$PATH" bash "$tree/scripts/release-check.sh" >"$log" 2>&1; then
  fail "release-check passed although cargo build failed"
fi
grep -q 'injected cargo failure' "$log" ||
  fail "abort run did not reach the injected cargo: $(show_log "$log" 2>&1)"
read_counts "$log"
ok_lines="$(grep -c '^OK:' "$log" || true)"
[[ "$failed" == 1 && "$passed" == "$ok_lines" && "$executed" == $((passed + 1)) ]] ||
  fail "abort run: executed=$executed passed=$passed failed=$failed with $ok_lines OK: lines"
printf 'PASS: release-check abort counts failed=1 after %s passed\n' "$passed"

printf 'PASS: verify_release_check_test_counts\n'
