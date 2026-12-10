#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

# Regression test for the `hex` packaging channel: `just build-package hex`,
# `just verify-package hex`, and the build and publish steps of
# .github/workflows/publish-hex.yml.
#
# The channel ships the codetracer_beam_recorder Hex package that mix.exs at
# the repository root describes. `build-package hex` must write that package's
# .tar with `mix hex.build`; `verify-package hex` must pass only when
# `mix hex.build` succeeds and prints no warning; the workflow must build and
# publish that package. All three used to look for rebar3_codetracer/mix.exs,
# which does not exist, and reported success anyway: build-package printed
# "nothing to archive yet" and exited 0, verify-package ignored mix's exit
# status and printed OK, and the publish step printed "nothing to publish" and
# exited 0. Passing a check that never ran is the defect, so every case below
# that cannot build the package must fail and say why.
#
# Each case runs on a scratch copy of the repository, so the working tree is
# never written to. The recipes run the real `mix hex.build`, which works
# offline but needs Hex (`mix local.hex --force`), as `just test` already does
# for the web fixtures. The workflow steps run with a stub `nix` whose `mix`
# only records where and how it was called, so nothing is fetched or
# published.

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
package=codetracer_beam_recorder

passes=0
failures=0
pass() {
  passes=$((passes + 1))
  printf 'PASS: %s\n' "$*"
}
fail() {
  failures=$((failures + 1))
  printf 'FAIL: %s\n' "$*" >&2
}
die() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}
# Prints a case's log under its FAIL line.
show() {
  sed 's/^/    | /' "$1" >&2
}

for tool in just mix python3 yq jq tar; do
  command -v "$tool" >/dev/null 2>&1 ||
    die "$tool is required; run this from the dev shell (nix develop)"
done

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# Outside any Mix project, so only the Hex archive decides the answer.
mkdir "$work/empty"
(cd "$work/empty" && mix help hex.build) </dev/null >/dev/null 2>&1 ||
  die "Hex is required by mix hex.build; install it with 'mix local.hex --force'"

# The scratch copies hold everything at the top of the repository except VCS
# state, build outputs and the test programs, none of which the channel reads.
pristine="$work/pristine"
mkdir "$pristine"
for entry in "$repo_root"/* "$repo_root"/.[!.]*; do
  case "${entry##*/}" in
  .git | .direnv | .repro | _build | deps | target | test-programs | result*) continue ;;
  esac
  cp -R "$entry" "$pristine/"
done
# A package that an earlier `just build-package hex` left behind is not one
# this test built.
stale=("$pristine"/*.tar)
((${#stale[@]} == 0)) || rm -f "${stale[@]}"

# Prints the path of a fresh scratch copy. Called as $(new_sandbox), so it
# keeps no state of its own.
new_sandbox() {
  local dir
  dir="$(mktemp -d "$work/case.XXXXXX")"
  cp -R "$pristine/." "$dir"
  printf '%s\n' "$dir"
}

# run_in <dir> <log> <command...>: runs <command> in <dir> with stdin closed
# (mix would otherwise offer to install Hex) and leaves its status in $rc.
rc=0
run_in() {
  local dir="$1" log="$2"
  shift 2
  rc=0
  (cd "$dir" && "$@") </dev/null >"$log" 2>&1 || rc=$?
}

# edit <file> <sed-script> <marker>: rewrites <file>, and stops the test when
# the edit did not take, so a reworded mix.exs cannot turn a case into a no-op.
edit() {
  local file="$1" script="$2" marker="$3"
  sed "$script" "$file" >"$file.edited"
  mv "$file.edited" "$file"
  grep -qF -- "$marker" "$file" ||
    die "could not edit ${file##*/} with '$script'; update this test"
}

tar_count() {
  local tars=("$1"/*.tar)
  printf '%s\n' "${#tars[@]}"
}

# ---------- the real package ----------
sb="$(new_sandbox)"
run_in "$sb" "$work/build.log" just build-package hex
tars=("$sb"/*.tar)
if [[ "$rc" == 0 && "${#tars[@]}" == 1 ]]; then
  tarball="${tars[0]}"
  members="$(tar -tf "$tarball" 2>/dev/null || true)"
  metadata="$(tar -xOf "$tarball" metadata.config 2>/dev/null || true)"
  contents="$(tar -xOf "$tarball" contents.tar.gz 2>/dev/null | tar -tzf - 2>/dev/null || true)"
  version="$(sed -n 's/^{<<"version">>,<<"\(.*\)">>}\.$/\1/p' <<<"$metadata")"
  problems=()
  for member in VERSION CHECKSUM metadata.config contents.tar.gz; do
    grep -qxF "$member" <<<"$members" || problems+=("it has no $member")
  done
  grep -qxF "{<<\"name\">>,<<\"$package\">>}." <<<"$metadata" ||
    problems+=("its metadata.config does not name $package")
  [[ -n "$version" && "${tarball##*/}" == "$package-$version.tar" ]] ||
    problems+=("it is named ${tarball##*/}, want $package-${version:-<version>}.tar")
  for file in mix.exs lib/mix/tasks/codetracer.record.ex; do
    grep -qxF "$file" <<<"$contents" || problems+=("its contents.tar.gz has no $file")
  done
  if ((${#problems[@]} == 0)); then
    pass "build-package hex wrote ${tarball##*/}, the Hex package mix.exs describes"
  else
    fail "build-package hex wrote ${tarball##*/}, but $(printf '%s; ' "${problems[@]}")"
  fi
else
  fail "build-package hex on the repository's mix.exs exited $rc and left $(tar_count "$sb") .tar file(s), want exit 0 and one $package-<version>.tar"
  show "$work/build.log"
fi

run_in "$sb" "$work/verify.log" just verify-package hex
if [[ "$rc" == 0 ]] && grep -qw OK "$work/verify.log" &&
  grep -qF "Building $package " "$work/verify.log" && ! grep -q 'SKIP' "$work/verify.log"; then
  pass "verify-package hex ran mix hex.build on $package and reported OK"
else
  fail "verify-package hex on the repository's mix.exs exited $rc; want exit 0, an OK line and mix hex.build's output for $package"
  show "$work/verify.log"
fi

# ---------- a package mix hex.build warns about ----------
sb="$(new_sandbox)"
edit "$sb/mix.exs" 's/licenses: \["Apache-2.0"\]/licenses: ["Apache-2.0", "Not-A-Real-License"]/' 'Not-A-Real-License'
run_in "$sb" "$work/warn.log" just verify-package hex
if [[ "$rc" != 0 ]] && ! grep -qw OK "$work/warn.log" && grep -qF 'Not-A-Real-License' "$work/warn.log"; then
  pass "verify-package hex fails when mix hex.build warns, and shows the warning"
else
  fail "verify-package hex exited $rc on a package mix hex.build warns about (a license SPDX does not know); want a non-zero exit, the warning and no OK line"
  show "$work/warn.log"
fi

# ---------- a package mix hex.build refuses ----------
sb="$(new_sandbox)"
edit "$sb/mix.exs" 's/files: \[/files: ["no-such-file", /' '"no-such-file"'
run_in "$sb" "$work/broken-build.log" just build-package hex
if [[ "$rc" != 0 && "$(tar_count "$sb")" == 0 ]]; then
  pass "build-package hex fails when mix hex.build fails"
else
  fail "build-package hex exited $rc on a package that lists a missing file; want a non-zero exit and no .tar"
  show "$work/broken-build.log"
fi
run_in "$sb" "$work/broken-verify.log" just verify-package hex
if [[ "$rc" != 0 ]] && ! grep -qw OK "$work/broken-verify.log"; then
  pass "verify-package hex fails when mix hex.build fails"
else
  fail "verify-package hex exited $rc on a package that lists a missing file; want a non-zero exit and no OK line"
  show "$work/broken-verify.log"
fi

# ---------- no mix.exs ----------
# A missing package definition is a failed check, not one that cannot run, so
# CT_VERIFY_STRICT=0 does not excuse it.
sb="$(new_sandbox)"
rm "$sb/mix.exs"
run_in "$sb" "$work/nomix-build.log" just build-package hex
if [[ "$rc" != 0 && "$(tar_count "$sb")" == 0 ]] && grep -qF 'mix.exs' "$work/nomix-build.log"; then
  pass "build-package hex fails without mix.exs and names it"
else
  fail "build-package hex exited $rc without mix.exs; want a non-zero exit that names mix.exs, and no .tar"
  show "$work/nomix-build.log"
fi
for strict in default 0; do
  if [[ "$strict" == default ]]; then
    run_in "$sb" "$work/nomix-verify.log" just verify-package hex
  else
    run_in "$sb" "$work/nomix-verify.log" env CT_VERIFY_STRICT=0 just verify-package hex
  fi
  if [[ "$rc" != 0 ]] && ! grep -qw OK "$work/nomix-verify.log" && grep -qF 'mix.exs' "$work/nomix-verify.log"; then
    pass "verify-package hex (CT_VERIFY_STRICT=$strict) fails without mix.exs and names it"
  else
    fail "verify-package hex (CT_VERIFY_STRICT=$strict) exited $rc without mix.exs; want a non-zero exit that names mix.exs, and no OK line"
    show "$work/nomix-verify.log"
  fi
done

# ---------- no mix on PATH ----------
# Strict by default: a check that cannot run fails, and CT_VERIFY_STRICT=0
# turns it into a SKIP line, never an OK.
toolbin="$work/toolbin"
mkdir "$toolbin"
for tool in just python3 bash; do
  ln -s "$(command -v "$tool")" "$toolbin/$tool"
done
sb="$(new_sandbox)"
run_in "$sb" "$work/nomixtool-build.log" env PATH="$toolbin" just build-package hex
if [[ "$rc" != 0 && "$(tar_count "$sb")" == 0 ]] && grep -qw mix "$work/nomixtool-build.log"; then
  pass "build-package hex fails when mix is not on PATH"
else
  fail "build-package hex exited $rc with no mix on PATH; want a non-zero exit that names mix, and no .tar"
  show "$work/nomixtool-build.log"
fi
run_in "$sb" "$work/nomixtool-verify.log" env PATH="$toolbin" just verify-package hex
if [[ "$rc" != 0 ]] && ! grep -qw OK "$work/nomixtool-verify.log" && grep -qw mix "$work/nomixtool-verify.log"; then
  pass "verify-package hex fails by default when mix is not on PATH"
else
  fail "verify-package hex exited $rc with no mix on PATH; want a non-zero exit that names mix, and no OK line"
  show "$work/nomixtool-verify.log"
fi
run_in "$sb" "$work/nomixtool-skip.log" env PATH="$toolbin" CT_VERIFY_STRICT=0 just verify-package hex
if [[ "$rc" == 0 ]] && grep -q 'SKIP:' "$work/nomixtool-skip.log" && ! grep -qw OK "$work/nomixtool-skip.log"; then
  pass "verify-package hex with CT_VERIFY_STRICT=0 and no mix prints SKIP, not OK"
else
  fail "verify-package hex with CT_VERIFY_STRICT=0 and no mix exited $rc; want exit 0, a SKIP: line and no OK line"
  show "$work/nomixtool-skip.log"
fi

# ---------- mix without Hex ----------
mkdir "$work/nohex-home" "$work/nohex-archives"
nohex=(env MIX_HOME="$work/nohex-home" MIX_ARCHIVES="$work/nohex-archives")
run_in "$sb" "$work/nohex-verify.log" "${nohex[@]}" just verify-package hex
if [[ "$rc" != 0 ]] && ! grep -qw OK "$work/nohex-verify.log" && grep -qw Hex "$work/nohex-verify.log"; then
  pass "verify-package hex fails by default when Hex is not installed"
else
  fail "verify-package hex exited $rc without Hex; want a non-zero exit that names Hex, and no OK line"
  show "$work/nohex-verify.log"
fi
run_in "$sb" "$work/nohex-skip.log" "${nohex[@]}" CT_VERIFY_STRICT=0 just verify-package hex
if [[ "$rc" == 0 ]] && grep -q 'SKIP:' "$work/nohex-skip.log" && ! grep -qw OK "$work/nohex-skip.log"; then
  pass "verify-package hex with CT_VERIFY_STRICT=0 and no Hex prints SKIP, not OK"
else
  fail "verify-package hex with CT_VERIFY_STRICT=0 and no Hex exited $rc; want exit 0, a SKIP: line and no OK line"
  show "$work/nohex-skip.log"
fi

# ---------- publish-hex.yml ----------
steps="$(yq -o=json '[.jobs[].steps[]]' "$pristine/.github/workflows/publish-hex.yml")"
# Prints the one step whose `run:` matches the regex $1.
the_step() {
  jq -e --arg re "$1" '[.[] | select((.run // "") | test($re))]
    | if length == 1 then .[0] else error("want one step that runs \($re), found \(length)") end' <<<"$steps"
}
build_step="$(the_step 'mix +hex\.build')" || die "publish-hex.yml: no single step runs mix hex.build"
publish_step="$(the_step 'mix +hex\.publish')" || die "publish-hex.yml: no single step runs mix hex.publish"

# The package is built on every run, dry runs included, and both steps run
# from the repository root, where mix.exs is.
if jq -e 'has("if") or has("working-directory")' <<<"$build_step" >/dev/null; then
  fail "publish-hex.yml: the mix hex.build step must run on every run, from the repository root; it has $(jq -c '{if, "working-directory"}' <<<"$build_step")"
else
  pass "publish-hex.yml builds the Hex package on every run"
fi
if jq -e 'has("working-directory")' <<<"$publish_step" >/dev/null; then
  fail "publish-hex.yml: the mix hex.publish step must run from the repository root"
else
  pass "publish-hex.yml publishes from the repository root"
fi
file_conditions="$(jq -r '.[] | .if // empty' <<<"$steps" | grep -E 'hashFiles|mix\.exs' || true)"
if [[ -z "$file_conditions" ]]; then
  pass "publish-hex.yml skips no step because a file is missing"
else
  fail "publish-hex.yml skips a step when a file is missing: $file_conditions"
fi

stubbin="$work/stubbin"
mkdir "$stubbin"
cat >"$stubbin/nix" <<'EOF'
#!/usr/bin/env bash
# Stands in for `nix shell <installables> -c <command...>`: runs <command> with
# the stub mix next to this file first on PATH, and fetches nothing.
[[ "${1:-}" == shell ]] || {
  echo "stub nix: unexpected invocation: nix $*" >&2
  exit 97
}
shift
while (($# > 0)) && [[ "$1" != -c && "$1" != --command ]]; do
  shift
done
(($# > 1)) || {
  echo "stub nix: no command to run" >&2
  exit 97
}
shift
exec "$@"
EOF
cat >"$stubbin/mix" <<'EOF'
#!/usr/bin/env bash
# Records where and how the workflow ran mix; builds and publishes nothing.
printf '%s\t%s\n' "$PWD" "$*" >>"$STUB_MIX_LOG"
EOF
chmod +x "$stubbin/nix" "$stubbin/mix"

# run_step <step-json> <dir> <log> [NAME=value...]: runs the step's `run:`
# script in <dir> the way GitHub runs it on Linux, with the stub nix first on
# PATH, and leaves its status in $rc and the mix calls in $work/mix-calls.
run_step() {
  local step="$1" dir="$2" log="$3"
  shift 3
  local script="$work/step.sh"
  jq -r '.run' <<<"$step" >"$script"
  grep -qF "\${{" "$script" &&
    die "a publish-hex.yml step script uses a \${{ }} expression, which this test cannot run; pass it through env:"
  : >"$work/mix-calls"
  rc=0
  (cd "$dir" && env "$@" PATH="$stubbin:$PATH" STUB_MIX_LOG="$work/mix-calls" \
    bash --noprofile --norc -eo pipefail "$script") </dev/null >"$log" 2>&1 || rc=$?
}
# Succeeds when mix ran in <dir> with arguments starting with <subcommand>.
ran_mix_in() {
  awk -F '\t' -v dir="$1" -v want="$2" '$1 == dir && index($2, want) == 1 { found = 1 } END { exit !found }' \
    "$work/mix-calls"
}

sb="$(new_sandbox)"
run_step "$build_step" "$sb" "$work/wf-build.log"
if [[ "$rc" == 0 ]] && ran_mix_in "$sb" hex.build; then
  pass "publish-hex.yml runs mix hex.build at the repository root"
else
  fail "publish-hex.yml's build step exited $rc; want exit 0 after mix hex.build at the repository root; mix calls (directory, arguments): $(cat "$work/mix-calls")"
  show "$work/wf-build.log"
fi
run_step "$publish_step" "$sb" "$work/wf-nokey.log" HEX_API_KEY=
if [[ "$rc" == 0 && ! -s "$work/mix-calls" ]] && grep -q '^::warning::' "$work/wf-nokey.log"; then
  pass "publish-hex.yml without HEX_API_KEY warns and publishes nothing"
else
  fail "publish-hex.yml's publish step without HEX_API_KEY exited $rc; want exit 0, a ::warning:: and no mix call"
  show "$work/wf-nokey.log"
fi
run_step "$publish_step" "$sb" "$work/wf-publish.log" HEX_API_KEY=not-a-real-key
if [[ "$rc" == 0 ]] && ran_mix_in "$sb" hex.publish; then
  pass "publish-hex.yml runs mix hex.publish at the repository root"
else
  fail "publish-hex.yml's publish step exited $rc; want exit 0 after mix hex.publish at the repository root; mix calls (directory, arguments): $(cat "$work/mix-calls")"
  show "$work/wf-publish.log"
fi

rm "$sb/mix.exs"
run_step "$build_step" "$sb" "$work/wf-build-nomix.log"
if [[ "$rc" != 0 && ! -s "$work/mix-calls" ]] && grep -qF 'mix.exs' "$work/wf-build-nomix.log"; then
  pass "publish-hex.yml's build step fails without mix.exs and names it"
else
  fail "publish-hex.yml's build step exited $rc without mix.exs; want a non-zero exit that names mix.exs, and no mix call"
  show "$work/wf-build-nomix.log"
fi
run_step "$publish_step" "$sb" "$work/wf-publish-nomix.log" HEX_API_KEY=not-a-real-key
if [[ "$rc" != 0 && ! -s "$work/mix-calls" ]] && grep -q '^::error::.*mix\.exs' "$work/wf-publish-nomix.log"; then
  pass "publish-hex.yml's publish step fails without mix.exs and names it"
else
  fail "publish-hex.yml's publish step exited $rc without mix.exs; want a non-zero exit, an ::error:: that names mix.exs, and no mix call"
  show "$work/wf-publish-nomix.log"
fi

if ((failures > 0)); then
  printf '\n%d of %d hex channel check(s) failed.\n' "$failures" $((passes + failures)) >&2
  exit 1
fi
printf 'PASS: verify_hex_package_channel (%d checks)\n' "$passes"
