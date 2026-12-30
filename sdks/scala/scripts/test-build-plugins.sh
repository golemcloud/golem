#!/usr/bin/env bash
# Tests golemBuildComponent of the sbt and Mill plugins on fixtures that both builds link:
# - `singleModuleFixture` ships the fullLinkJS module, and sbt and Mill ship the same bytes;
# - `dynamicImportFixture` splits into several modules (js.dynamicImport) and must fail the build.
# Both use custom .sourcemap names so the plugins cannot identify source maps by a .map suffix.
# Both fixtures live under test-build-plugins/; sbt/build.sbt and mill/build.mill define them.
#
# Needs sbt, Mill, and the guest runtime WASMs from scripts/generate-agent-guest-wasm.sh.
# Every check runs and reports on its own; the script fails at the end if any check failed.
set -uo pipefail
cd "$(dirname "$0")/.."

out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT
failures=()
fail() {
  failures+=("$1")
  echo "FAIL: $1" >&2
}

sbt_run() { sbt -batch -no-colors -Dsbt.supershell=false "$@"; }
mill_run() { (cd mill && mill --no-daemon --ticker false "$@"); }

describe() {
  local digest
  if command -v sha256sum >/dev/null 2>&1; then
    digest=$(sha256sum "$1")
  else
    digest=$(shasum -a 256 "$1")
  fi
  echo "$(wc -c <"$1") bytes, sha256 ${digest%% *}"
}

# Checks that the bundle equals the fullLinkJS module and differs from the fastLinkJS module.
expect_full_link() {
  local tool=$1 bundle=$2 full=$3 fast=$4
  if [[ ! -f "$bundle" ]]; then
    fail "$tool: golemBuildComponent wrote no bundle for the single module fixture"
    return
  fi
  if [[ ! -f "$full" ]]; then
    fail "$tool: the fullLinkJS module $full is missing"
  elif ! cmp -s "$bundle" "$full"; then
    fail "$tool: the bundle ($(describe "$bundle")) is not the fullLinkJS module $full"
  fi
  if [[ ! -f "$fast" ]]; then
    fail "$tool: the fastLinkJS module $fast is missing"
  elif cmp -s "$bundle" "$fast"; then
    fail "$tool: the bundle equals the fastLinkJS module $fast"
  fi
}

# Checks that a split linker output fails golemBuildComponent with an error naming every module.
expect_split_rejected() {
  local tool=$1 status=$2 log=$3 linker_dir=$4 bundle=$5
  local modules file
  modules=$(for file in "$linker_dir"/*.js; do
    [[ ! -f "$file" ]] || printf '%s\n' "${file##*/}"
  done | sort)
  if (($(grep -c . <<<"$modules") < 2)); then
    fail "$tool: the dynamic import fixture did not link into several modules in $linker_dir"
  fi
  ((status != 0)) || fail "$tool: golemBuildComponent succeeded on split linker output"
  [[ ! -e "$bundle" ]] || fail "$tool: golemBuildComponent wrote a bundle from split linker output"
  grep -q "needs a single module" <<<"$log" ||
    fail "$tool: the error does not say that a Golem component needs a single module"
  local module
  for module in $modules; do
    grep -qF "$module" <<<"$log" || fail "$tool: the error does not name the module $module"
  done
}

# Filesystem metadata must not turn a cached single-module link into a split output.
expect_cached_output() (
  local linker_dir=$1 bundle=$2
  shift 2
  local metadata="$linker_dir/._golem-build-check-$$"
  trap 'rm -f "$metadata"' EXIT
  touch "$metadata" || return 1
  "$@" && cmp -s "$bundle" "$linker_dir/main.js"
)

echo "==> sbt: single module fixture"
sbt_run "singleModuleFixture/fastLinkJS" "singleModuleFixture/golemBuildComponent single $out/sbt.js" ||
  fail "sbt: golemBuildComponent failed on the single module fixture"
sbt_target=test-build-plugins/single-module/target/scala-3.3.7
expect_full_link sbt "$out/sbt.js" "$sbt_target/singlemodulefixture-opt/main.js" \
  "$sbt_target/singlemodulefixture-fastopt/main.js"
expect_cached_output "$sbt_target/singlemodulefixture-opt" "$out/sbt-cached.js" \
  sbt_run "singleModuleFixture/golemBuildComponent single $out/sbt-cached.js" ||
  fail "sbt: filesystem metadata changed the cached single-module build"

echo "==> Mill: single module fixture"
mill_run singleModuleFixture.fastLinkJS + \
  singleModuleFixture.golemBuildComponent --component single --outPath "$out/mill.js" ||
  fail "Mill: golemBuildComponent failed on the single module fixture"
expect_full_link Mill "$out/mill.js" mill/out/singleModuleFixture/fullLinkJS.dest/main.js \
  mill/out/singleModuleFixture/fastLinkJS.dest/main.js
expect_cached_output mill/out/singleModuleFixture/fullLinkJS.dest "$out/mill-cached.js" \
  mill_run singleModuleFixture.golemBuildComponent --component single --outPath "$out/mill-cached.js" ||
  fail "Mill: filesystem metadata changed the cached single-module build"

echo "==> Mill: missing cached module"
(
  main=mill/out/singleModuleFixture/fullLinkJS.dest/main.js
  trap 'mv "$out/mill-main.js" "$main"' EXIT
  mv "$main" "$out/mill-main.js" || exit 1
  log=$(mill_run singleModuleFixture.golemBuildComponent --component single --outPath "$out/mill-missing.js" 2>&1)
  status=$?
  echo "$log"
  ((status != 0)) && [[ ! -e "$out/mill-missing.js" ]] &&
    grep -q "linker output not found" <<<"$log" && grep -q "clean" <<<"$log" &&
    ! grep -q "needs a single module" <<<"$log"
) || fail "Mill: missing cached output did not report how to rebuild it"

if [[ -f "$out/sbt.js" && -f "$out/mill.js" ]] && ! cmp -s "$out/sbt.js" "$out/mill.js"; then
  fail "sbt and Mill bundles of the same source differ: sbt $(describe "$out/sbt.js"), Mill $(describe "$out/mill.js")"
fi

echo "==> sbt: dot-prefixed module"
sbt_run 'set singleModuleFixture / scalaJSLinkerConfig ~= (c => c.withOutputPatterns(c.outputPatterns.withJSFile(".%s.js")))' \
  "singleModuleFixture/golemBuildComponent hidden $out/sbt-hidden.js" ||
  fail "sbt: golemBuildComponent rejected a dot-prefixed JavaScript module"
cmp -s "$out/sbt-hidden.js" "$sbt_target/singlemodulefixture-opt/.main.js" ||
  fail "sbt: the dot-prefixed module was not copied to the bundle"

echo "==> sbt: dynamic import fixture"
log=$(sbt_run "dynamicImportFixture/golemBuildComponent dynamic $out/sbt-dynamic.js" 2>&1)
status=$?
echo "$log"
expect_split_rejected sbt "$status" "$log" \
  test-build-plugins/dynamic-import/target/scala-3.3.7/dynamicimportfixture-opt "$out/sbt-dynamic.js"

echo "==> Mill: dynamic import fixture"
log=$(mill_run dynamicImportFixture.golemBuildComponent --component dynamic --outPath "$out/mill-dynamic.js" 2>&1)
status=$?
echo "$log"
expect_split_rejected Mill "$status" "$log" mill/out/dynamicImportFixture/fullLinkJS.dest "$out/mill-dynamic.js"

# Each plugin writes the template's name table next to the guest runtime, and restores it when only
# the table is missing, as in an application prepared before the plugins copied it. Restoring the
# table keeps the modification time of the guest runtime, which the CLI compares to decide whether
# `preinitializeJs` runs again.
generated=test-build-plugins/single-module/.generated
expect_name_table() {
  local tool=$1 resources=$2
  cmp -s "$generated/agent_guest.names.json" "$resources/agent_guest.names.json" ||
    fail "$tool: $generated has no copy of the embedded agent_guest.names.json"
}
remove_name_table_only() {
  touch -t 200001010000 "$out/old-stamp" "$generated/agent_guest.wasm"
  rm -f "$generated/agent_guest.names.json"
}
expect_guest_runtime_kept() {
  [[ ! "$generated/agent_guest.wasm" -nt "$out/old-stamp" ]] ||
    fail "$1: restoring the name table rewrote the unchanged agent_guest.wasm"
}

echo "==> sbt: guest runtime name table"
rm -rf "$generated"
sbt_run "singleModuleFixture/golemWriteAgentGuestWasm" || fail "sbt: golemWriteAgentGuestWasm failed"
expect_name_table "sbt golemWriteAgentGuestWasm" sbt/src/main/resources/golem/wasm
remove_name_table_only
sbt_run "singleModuleFixture/golemPrepare" || fail "sbt: golemPrepare failed"
expect_name_table "sbt golemPrepare" sbt/src/main/resources/golem/wasm
expect_guest_runtime_kept "sbt golemPrepare"

echo "==> Mill: guest runtime name table"
rm -rf "$generated"
mill_run singleModuleFixture.golemPrepare || fail "Mill: golemPrepare failed"
expect_name_table "Mill golemPrepare" mill/resources/golem/wasm
remove_name_table_only
mill_run singleModuleFixture.golemPrepare || fail "Mill: golemPrepare failed without the name table"
expect_name_table "Mill golemPrepare without the table" mill/resources/golem/wasm
expect_guest_runtime_kept "Mill golemPrepare"
rm -rf "$generated"

if ((${#failures[@]})); then
  echo "${#failures[@]} build plugin check(s) failed:" >&2
  printf '  - %s\n' "${failures[@]}" >&2
  exit 1
fi
echo "All build plugin checks passed."
