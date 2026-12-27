#!/usr/bin/env bash
set -euo pipefail

# Smoke test of the bundled Hex package that codetracer-launcher's
# packaging/hex/build_hex.exs builds from this recorder's lib/ tree. The
# `hex bundling smoke-test` job of .github/workflows/launcher-integration.yml
# runs it; tests/verify-hex-smoke-test.sh holds its contract.
#
# usage: hex-smoke-test.sh <package.tar> <recorder-src>
#
#   <package.tar>    the package, e.g. dist/codetracer-0.1.0-linux-musl-x86_64.tar
#   <recorder-src>   the tree the build vendored (CT_RECORDER_SRC), this
#                    repository's lib/
#
# Checks, each counted once:
#   1. the archive has the Hex package tarball layout: VERSION,
#      metadata.config and contents.tar.gz
#      (https://github.com/hexpm/specifications/blob/main/package_tarball.md);
#   2. contents.tar.gz extracts;
#   3. priv/ct, the launcher binary, is an executable file;
#   4. `priv/ct --version` prints `ct <major>.<minor>...`;
#   5. priv/recorder/ is the recorder source tree, byte for byte, less the
#      directories build_hex.exs does not copy.
#
# Every check runs, even after an earlier one failed, and the script ends with
# one counter line in the form CI's test audit reads,
#
#   TEST-COUNTS: executed=N passed=N failed=N skipped=N
#
# then exits 1 if any check failed. A usage error exits 2 without a counter
# line: no check ran. The launcher's size cap is not checked here; the
# launcher's own build.sh enforces it in the job's "Build launcher" step.

usage() {
  printf 'usage: %s <package.tar> <recorder-src>\n' "$(basename "$0")" >&2
  exit 2
}

[[ $# == 2 ]] || usage
package="$1"
recorder_src="$2"
[[ -f "$package" ]] || {
  printf 'hex-smoke-test: no such package: %s\n' "$package" >&2
  exit 2
}
[[ -d "$recorder_src" ]] || {
  printf 'hex-smoke-test: no such recorder source tree: %s\n' "$recorder_src" >&2
  exit 2
}

passed=0
failed=0
pass() {
  passed=$((passed + 1))
  printf 'PASS: %s\n' "$*"
}
fail() {
  failed=$((failed + 1))
  printf 'FAIL: %s\n' "$*"
}

sandbox="$(mktemp -d)"
trap 'rm -rf "$sandbox"' EXIT

# ---------- 1. Hex package layout ----------
missing=()
if members="$(tar -tf "$package" 2>/dev/null)"; then
  for member in VERSION metadata.config contents.tar.gz; do
    grep -qxF "$member" <<<"$members" || missing+=("$member")
  done
else
  missing=("(not a tar archive)")
fi
if ((${#missing[@]} == 0)); then
  pass "$package has the Hex package layout (VERSION, metadata.config, contents.tar.gz)"
else
  fail "$package lacks ${missing[*]}"
fi

# ---------- 2. contents.tar.gz extracts ----------
payload="$sandbox/payload"
mkdir -p "$payload"
if tar -xf "$package" -C "$sandbox" contents.tar.gz 2>/dev/null &&
  tar -xzf "$sandbox/contents.tar.gz" -C "$payload" 2>/dev/null; then
  pass "contents.tar.gz extracts"
else
  fail "contents.tar.gz does not extract from $package"
fi

# ---------- 3. the launcher binary ----------
ct="$payload/priv/ct"
if [[ -f "$ct" && -x "$ct" ]]; then
  pass "priv/ct is an executable file ($(wc -c <"$ct") bytes)"
else
  fail "priv/ct is missing or not executable"
fi

# ---------- 4. ct --version ----------
# The binary must exit 0 as well as print the version: a launcher that prints
# it and then crashes is broken.
version_out=""
version_rc=0
if [[ -x "$ct" ]]; then
  version_out="$("$ct" --version 2>&1)" || version_rc=$?
fi
if ((version_rc == 0)) && grep -qE '^ct [0-9]+\.[0-9]+' <<<"$version_out"; then
  pass "priv/ct --version: $version_out"
else
  fail "priv/ct --version exited $version_rc and printed '${version_out}', want exit 0 and 'ct <major>.<minor>'"
fi

# ---------- 5. the vendored recorder ----------
# The directories build_hex.exs's copy_tree skips.
excludes=(.git node_modules target vendor _build deps)
diff_args=()
for e in "${excludes[@]}"; do
  diff_args+=(--exclude="$e")
done
vendored="$payload/priv/recorder"
if [[ -d "$vendored" ]] &&
  diff_out="$(diff -r "${diff_args[@]}" "$recorder_src" "$vendored" 2>&1)"; then
  pass "priv/recorder/ matches $recorder_src"
else
  fail "priv/recorder/ does not match $recorder_src: ${diff_out:-missing}"
fi

printf 'TEST-COUNTS: executed=%d passed=%d failed=%d skipped=0\n' \
  $((passed + failed)) "$passed" "$failed"
((failed == 0)) || exit 1
