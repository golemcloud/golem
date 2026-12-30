#!/bin/bash
set -euo pipefail
IFS=$'\n\t'

# Spread the multi-component applications across chunks to balance compilation cost.
rust_test_apps=("tool-streaming" "agent-initializer" "external-durable-streams" "agent-counters-v2" "trapped-leaf-observer" "agent-updates-v1" "agent-mcp" "agent-updates-v4" "tool-runtime-bypass" "agent-sdk-rust" "agent-counters" "agent-updates-v3" "initial-file-system" "scalability" "output-redaction" "host-api-tests" "agent-updates-v2" "oplog-processor" "audit-middleware" "agent-invocation-context" "http-tests" "fault-matrix-rust" "gc-heap" "snapshot-decline" "tool-http-routes")
ts_test_apps=("agent-constructor-parameter-echo" "agent-promise" "agent-sdk-ts" "agent-self-rpc" "agent-rpc" "tool-streaming-ts" "git-network-probe" "fault-matrix-ts" "startup-http-ts")
effect_test_apps=("agent-sdk-effect" "tool-streaming-effect" "snapshot-sqlite-effect" "permissions-effect" "http-update-effect" "custom-durability-effect" "fault-matrix-effect")
scala_test_apps=("agent-sdk-scala" "tool-streaming-scala" "fault-matrix-scala" "static-config-scala" "oplog-processor-scala")
moonbit_test_apps=("tool-streaming-moonbit" "tool-streaming-moonbit-lifecycle-gol40" "agent-sdk-moonbit" "agent-config-moonbit" "fault-matrix-moonbit" "oplog-processor-moonbit")
go_test_apps=("agent-sdk-go" "agent-rpc-go" "tool-streaming-go" "fault-matrix-go" "oplog-processor-go")
benchmark_apps=("benchmarks")

RUST_CHUNKS=3 # Number of chunks to split rust apps into for parallel CI builds
TS_CHUNKS=1   # Number of chunks to split ts apps into for parallel CI builds
GO_CHUNKS=1   # Number of chunks to split go apps into for parallel CI builds

# Optional arguments:
# - clean: clean all projects without building
# - rebuild: clean all projects before building them
# - check: run only `golem-cli build --step check` for selected projects
# - rust / ts / scala / moonbit / benchmarks: build only the specified group
# - rust-N / ts-N: build only the Nth chunk of that group (for parallel CI)
# - list-groups: print available group names for CI matrix generation
# - list-apps: print group and application directory, tab-separated
# - --app NAME: select one normal test application, without benchmarks or retention fixtures

list_apps() {
  printf 'rust\t%s\n' "${rust_test_apps[@]}"
  printf 'ts\t%s\n' "${ts_test_apps[@]}"
  printf 'effect\t%s\n' "${effect_test_apps[@]}"
  printf 'scala\t%s\n' "${scala_test_apps[@]}"
  printf 'moonbit\t%s\n' "${moonbit_test_apps[@]}"
  printf 'go\t%s\n' "${go_test_apps[@]}"
}

# Slice an array into a chunk and assign the result to an output array variable.
# Usage: get_chunk output_var source_array_var chunk_index total_chunks
# chunk_index is 1-based.
get_chunk() {
  local out_name=$1
  local arr_name=$2
  local chunk_idx=$3
  local total_chunks=$4
  local len chunk_size start count

  eval "len=\${#${arr_name}[@]}"

  if [ "$total_chunks" -lt 1 ] || [ "$chunk_idx" -lt 1 ] || [ "$chunk_idx" -gt "$total_chunks" ]; then
    echo "Invalid chunk index: $chunk_idx (expected 1..$total_chunks)" >&2
    return 1
  fi

  chunk_size=$(( (len + total_chunks - 1) / total_chunks ))
  start=$(( (chunk_idx - 1) * chunk_size ))

  if [ "$start" -ge "$len" ] || [ "$chunk_size" -eq 0 ]; then
    eval "$out_name=()"
    return 0
  fi

  count=$chunk_size
  if [ $(( start + count )) -gt "$len" ]; then
    count=$(( len - start ))
  fi

  local i
  eval "$out_name=()"
  for ((i=start; i<start+count; i++)); do
    eval "$out_name+=(\"\${${arr_name}[$i]}\")"
  done
}

# Print available groups as a JSON array for CI matrix generation.
print_groups_json() {
  local i sep=""
  printf '['
  for ((i=1; i<=RUST_CHUNKS; i++)); do
    printf '%s{"name":"rust-%d","needs-node":false,"needs-moonbit":false}' "$sep" "$i"
    sep=","
  done
  for ((i=1; i<=TS_CHUNKS; i++)); do
    printf '%s{"name":"ts-%d","needs-node":true,"needs-moonbit":true}' "$sep" "$i"
    sep=","
  done
  printf '%s{"name":"effect","needs-node":true,"needs-effect":true}' "$sep"
  printf '%s{"name":"scala","needs-node":false,"needs-scala":true,"expected-artifacts":"golem_it_agent_sdk_scala.wasm golem_it_tool_streaming_scala.wasm golem_it_fault_matrix_scala.wasm golem_it_static_config_scala.wasm"}' "$sep"
  printf ',{"name":"moonbit","needs-node":false,"needs-moonbit":true}'
  for ((i=1; i<=GO_CHUNKS; i++)); do
    printf ',{"name":"go-%d","needs-node":false,"needs-go":true}' "$i"
  done
  printf ',{"name":"benchmarks","needs-node":true,"needs-effect":true,"needs-moonbit":true,"needs-scala":true,"needs-go":true}]\n'
}

clean_only=false
rebuild=false
check_only=false
single_group=false
group=""
selected_app=""
if [ "$#" -eq 1 ]; then
  case "$1" in
    list-groups) print_groups_json; exit 0 ;;
    list-apps) list_apps; exit 0 ;;
  esac
fi
while [ "$#" -gt 0 ]; do
  arg=$1
  shift
  case "$arg" in
    clean)
      clean_only=true
      ;;
    rebuild)
      rebuild=true
      ;;
    check)
      check_only=true
      ;;
    --app|rust|ts|effect|scala|moonbit|go|benchmarks|rust-*|ts-*|go-*)
      if [ "$single_group" = true ]; then
        echo "Select only one group or --app NAME" >&2
        exit 1
      fi
      single_group=true
      if [ "$arg" = --app ]; then
        selected_app=${1:-}
        while read -r language name; do
          if [ "$name" = "$selected_app" ]; then
            group=$language
            break
          fi
        done < <(list_apps)
        if [ -z "$group" ]; then
          echo "Unknown application: $selected_app (see list-apps)" >&2
          exit 1
        fi
        shift
      else
        group="$arg"
        if [[ "$arg" == *-* ]]; then
          chunk_idx=${arg#*-}
          if [[ ! "$chunk_idx" =~ ^[1-9][0-9]*$ ]]; then
            echo "Invalid chunk index: $chunk_idx" >&2
            exit 1
          fi
          case "$arg" in
            rust-*) get_chunk chunk_apps rust_test_apps "$chunk_idx" "$RUST_CHUNKS" ;;
            ts-*) get_chunk chunk_apps ts_test_apps "$chunk_idx" "$TS_CHUNKS" ;;
            go-*) get_chunk chunk_apps go_test_apps "$chunk_idx" "$GO_CHUNKS" ;;
          esac
        fi
      fi
      ;;
    *)
      echo "Unknown argument: $arg" >&2
      exit 1
      ;;
  esac
done

if [ "$check_only" = true ] && { [ "$clean_only" = true ] || [ "$rebuild" = true ]; }; then
  echo "'check' mode cannot be combined with 'clean' or 'rebuild'" >&2
  exit 1
fi

# Resolve the cargo target directory robustly so the script works even when the
# target dir is redirected (e.g. via CARGO_TARGET_DIR, cargo config, or a cargo
# wrapper). Falls back to CARGO_TARGET_DIR, then the default `<repo>/target`.
resolve_target_dir() {
  local repo_root="$1"
  local target_dir=""
  if command -v cargo >/dev/null 2>&1; then
    target_dir=$( (cd "$repo_root" && cargo metadata --no-deps --format-version 1 2>/dev/null) \
      | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
  fi
  if [ -z "$target_dir" ]; then
    target_dir="${CARGO_TARGET_DIR:-${repo_root}/target}"
  fi
  printf '%s' "$target_dir"
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd -P)"
cd "$SCRIPT_DIR"
export GOLEM_RUST_PATH="${REPO_ROOT}/sdks/rust/golem-rust"
if [[ -n "${CARGO_MAKE_CRATE_TARGET_DIRECTORY:-}" ]]; then
  TARGET_DIR="$CARGO_MAKE_CRATE_TARGET_DIRECTORY"
else
  TARGET_DIR="$(resolve_target_dir "$REPO_ROOT")"
fi

if [[ -z "${GOLEM_CLI:-}" ]]; then
  cli_candidates=(
    "${TARGET_DIR}/debug/golem"
    "${TARGET_DIR}/debug/golem.exe"
    "${TARGET_DIR}/debug/golem-cli"
    "${TARGET_DIR}/debug/golem-cli.exe"
    "${TARGET_DIR}/release/golem"
    "${TARGET_DIR}/release/golem.exe"
    "${TARGET_DIR}/release/golem-cli"
    "${TARGET_DIR}/release/golem-cli.exe"
  )
  for candidate in "${cli_candidates[@]}"; do
    if [[ -x "$candidate" ]]; then
      GOLEM_CLI="$candidate"
      break
    fi
  done

  if [[ -z "${GOLEM_CLI:-}" ]]; then
    if command -v golem >/dev/null 2>&1; then
      GOLEM_CLI="$(command -v golem)"
    elif command -v golem-cli >/dev/null 2>&1; then
      GOLEM_CLI="$(command -v golem-cli)"
    else
      echo "Test components require a pre-built or globally installed golem or golem-cli" >&2
      exit 1
    fi
  fi
fi

if [[ "$GOLEM_CLI" == */* && "$GOLEM_CLI" != /* ]]; then
  GOLEM_CLI="${REPO_ROOT}/${GOLEM_CLI}"
fi

should_clean() {
  [ "$clean_only" = true ] || [ "$rebuild" = true ]
}

restore_fixture() {
  [ -n "${GOLEM_FIXTURE_CACHE:-}" ] && [ "$clean_only" = false ] && [ "$check_only" = false ] &&
    bun "${REPO_ROOT}/.github/main-validation/fixture-cache.ts" restore "$1" "$2"
}

stage_fixture() {
  if [ -n "${GOLEM_FIXTURE_CACHE:-}" ] && [ "$clean_only" = false ] && [ "$check_only" = false ]; then
    bun "${REPO_ROOT}/.github/main-validation/fixture-cache.ts" stage "$1" "$2" ||
      echo "Fixture cache stage unavailable: $1 ($2); continuing without reuse" >&2
  fi
}

clean_failures=0

clean_current_app() {
  local current_dir
  current_dir="$(pwd -P)"
  case "${current_dir}/" in
    "${REPO_ROOT}/test-components/"*) ;;
    *)
      echo "Warning: refusing to clean test component outside ${REPO_ROOT}/test-components: ${current_dir}" >&2
      if [ "$clean_only" = true ]; then
        clean_failures=$((clean_failures + 1))
        return 0
      else
        return 1
      fi
      ;;
  esac

  local clean_failed=false
  if ! "$GOLEM_CLI" clean --yes; then
    clean_failed=true
  fi

  if [ "$clean_failed" = true ]; then
    if [ "$clean_only" = true ]; then
      echo "Warning: failed to clean ${current_dir}; continuing" >&2
      clean_failures=$((clean_failures + 1))
    else
      return 1
    fi
  fi
}

if [ "$clean_only" = true ] && [ "$single_group" = false ]; then
  for app_manifest in "$SCRIPT_DIR"/*/golem.yaml; do
    [ -f "$app_manifest" ] || continue
    pushd "$(dirname "$app_manifest")"
    clean_current_app
    popd
  done
  if [ "$clean_failures" -gt 0 ]; then
    echo "Failed to clean ${clean_failures} test component application(s)" >&2
    exit 1
  fi
  exit 0
fi

if [ "$clean_only" = false ] && [ "$check_only" = false ] &&
  { [ "$single_group" = false ] || [[ "$group" == go || "$group" == go-* || "$group" == benchmarks ]]; }; then
  # Git does not track the SDK's generated WIT bindings, and builds below skip the CLI check
  # that refuses stale bindings. The generation uses the SDK's synchronized wit/ copy.
  (cd "$REPO_ROOT" && cargo make --disable-check-for-updates --skip-tasks '^wit$' generate-sdk-go-bindings)
fi

build_rust_apps() {
  local apps=("$@")
  if [ "$clean_only" = true ]; then
    echo "Cleaning Rust test apps"
  elif [ "$check_only" = true ]; then
    echo "Checking Rust test apps"
  else
    echo "Building Rust test apps"
  fi
  for subdir in "${apps[@]}"; do
    pushd "$subdir" || exit

    if restore_fixture "$subdir" release; then
      popd || exit
      continue
    fi

    if should_clean; then
      echo "Cleaning $subdir..."
      clean_current_app
    fi

    if [ "$check_only" = true ]; then
      echo "Checking $subdir..."
      "$GOLEM_CLI" build --step check --yes
    elif [ "$clean_only" = false ]; then
      echo "Building $subdir..."
      if [ -n "${CARGO_TARGET_DIR:-}" ] && [ -f Cargo.toml ]; then
        # Independent fixtures can use the same Cargo package name and output path.
        # Remove root package artifacts while retaining compiled dependencies.
        cargo clean --package "$(cargo pkgid)" --target wasm32-wasip2 --release
      fi
      "$GOLEM_CLI" --preset release build --yes --skip-check
      "$GOLEM_CLI" --preset release exec copy
      stage_fixture "$subdir" release
    fi

    popd || exit
  done
}

build_retention_fixtures() {
  if [ "$clean_only" = true ] || [ "$check_only" = true ]; then
    return 0
  fi
  # Named, unstripped components for the retention test in golem-size-analysis.
  echo "Building retention fixtures..."
  local manifest="${SCRIPT_DIR}/size-analysis/fixtures/Cargo.toml"
  cargo build --locked --manifest-path "$manifest" --target wasm32-wasip2 --release \
    -p retention-canonical-floor -p retention-empty -p retention-non-reflective -p retention-reflection
  local release_dir
  release_dir="$(resolve_target_dir "${SCRIPT_DIR}/size-analysis/fixtures")/wasm32-wasip2/release"
  for fixture in retention_canonical_floor retention_empty retention_non_reflective retention_reflection; do
    cp "${release_dir}/${fixture}.wasm" "${SCRIPT_DIR}/${fixture}.wasm"
  done
}

build_go_apps() {
  local apps=("$@")
  if [ "$clean_only" = true ]; then
    echo "Cleaning Go test apps"
  elif [ "$check_only" = true ]; then
    echo "Checking Go test apps"
  else
    echo "Building Go test apps"
  fi
  TEST_COMP_DIR="$(pwd)"
  export GOLEM_GO_PATH="${TEST_COMP_DIR}/../sdks/go/golem"
  for subdir in "${apps[@]}"; do
    pushd "$subdir" || exit

    if restore_fixture "$subdir" release; then
      popd || exit
      continue
    fi

    if should_clean; then
      echo "Cleaning $subdir..."
      clean_current_app
    fi

    if [ "$check_only" = true ]; then
      echo "Checking $subdir..."
      "$GOLEM_CLI" build --step check --yes
    elif [ "$clean_only" = false ]; then
      echo "Building $subdir..."
      "$GOLEM_CLI" --preset release build --yes --skip-check
      "$GOLEM_CLI" --preset release exec copy
      stage_fixture "$subdir" release
    fi

    popd || exit
  done
}

build_node_apps() {
  local apps=("$@")
  local label="${NODE_GROUP_LABEL:-Node}"
  if [ "$clean_only" = true ]; then
    echo "Cleaning $label test apps"
  elif [ "$check_only" = true ]; then
    echo "Checking $label test apps"
  else
    echo "Building $label test apps"
  fi
  for subdir in "${apps[@]}"; do
    pushd "$subdir" || exit

    local preset="${GOLEM_TS_PRESET:-optimized}"
    # Its module initialization awaits HTTP when the agent starts, not when the component builds.
    if [ "$subdir" = "startup-http-ts" ]; then
      preset=quick
    fi
    if restore_fixture "$subdir" "$preset"; then
      popd || exit
      continue
    fi

    if should_clean; then
      echo "Cleaning $subdir..."
      rm -rf node_modules
      clean_current_app
    fi

    if [ "$subdir" = "benchmarks" ]; then
      for app in benchmark-{agent,recovery}-{scala,moonbit,go}; do
        manifest="$app/golem.yaml"
        if should_clean; then
          "$GOLEM_CLI" -A "$manifest" clean --yes
        fi
        if [ "$check_only" = true ]; then
          "$GOLEM_CLI" -A "$manifest" build --step check --yes
        elif [ "$clean_only" = false ]; then
          "$GOLEM_CLI" -A "$manifest" --preset release build --yes --skip-check
          "$GOLEM_CLI" -A "$manifest" --preset release exec copy
        fi
      done
    fi

    if [ "$check_only" = true ]; then
      echo "Checking $subdir..."
      "$GOLEM_CLI" build --step check --yes
    elif [ "$clean_only" = false ]; then
      echo "Building $subdir..."
      npm install
      "$GOLEM_CLI" --preset "$preset" build --yes --skip-check
      "$GOLEM_CLI" --preset "$preset" exec copy
      stage_fixture "$subdir" "$preset"
    fi

    popd || exit
  done
}

build_sdk_apps() {
  local label=$1
  shift
  local apps=("$@")
  if [ "$clean_only" = true ]; then
    echo "Cleaning $label test apps"
  elif [ "$check_only" = true ]; then
    echo "Checking $label test apps"
  else
    echo "Building $label test apps"
  fi
  for subdir in "${apps[@]}"; do
    pushd "$subdir" || exit

    if restore_fixture "$subdir" release; then
      popd || exit
      continue
    fi

    if should_clean; then
      echo "Cleaning $subdir..."
      clean_current_app
    fi

    if [ "$check_only" = true ]; then
      echo "Checking $subdir..."
      "$GOLEM_CLI" build --step check --yes
    elif [ "$clean_only" = false ]; then
      echo "Building $subdir..."
      "$GOLEM_CLI" --preset release build --yes --skip-check
      "$GOLEM_CLI" --preset release exec copy
      case "$subdir" in
        agent-sdk-scala)
          test -s ../golem_it_agent_sdk_scala.wasm
          ;;
        tool-streaming-scala)
          test -s ../golem_it_tool_streaming_scala.wasm
          ;;
        fault-matrix-scala)
          test -s ../golem_it_fault_matrix_scala.wasm
          ;;
        tool-streaming-moonbit)
          test -s ../golem_it_tool_streaming_moonbit.wasm
          ;;
        tool-streaming-moonbit-lifecycle-gol40)
          test -s ../golem_it_tool_streaming_moonbit_lifecycle_gol40.wasm
          ;;
        agent-sdk-moonbit)
          test -s ../golem_it_agent_sdk_moonbit.wasm
          "$GOLEM_CLI" --preset release-gc build --yes --skip-check
          "$GOLEM_CLI" --preset release-gc exec copy
          test -s ../golem_it_agent_sdk_moonbit_gc.wasm
          ;;
        agent-config-moonbit)
          test -s ../golem_it_agent_config_moonbit.wasm
          ;;
        fault-matrix-moonbit)
          test -s ../golem_it_fault_matrix_moonbit.wasm
          ;;
      esac
      stage_fixture "$subdir" release
    fi

    popd || exit
  done
}

if [ -n "$selected_app" ]; then
  case "$group" in
    rust) rust_test_apps=("$selected_app") ;;
    ts) ts_test_apps=("$selected_app") ;;
    effect) effect_test_apps=("$selected_app") ;;
    scala) scala_test_apps=("$selected_app") ;;
    moonbit) moonbit_test_apps=("$selected_app") ;;
    go) go_test_apps=("$selected_app") ;;
  esac
fi

# Handle chunk groups (rust-N, ts-N) or full groups
if [[ "$group" == rust-* ]]; then
  echo "Rust chunk $chunk_idx/$RUST_CHUNKS: ${chunk_apps[*]}"
  build_rust_apps "${chunk_apps[@]}"
  if [ "$chunk_idx" -eq 1 ]; then
    build_retention_fixtures
  fi
elif [ "$single_group" = "false" ] || [ "$group" = "rust" ]; then
  build_rust_apps "${rust_test_apps[@]}"
  if [ -z "$selected_app" ]; then
    build_retention_fixtures
  fi
fi

if [[ "$group" == ts-* ]]; then
  echo "TS chunk $chunk_idx/$TS_CHUNKS: ${chunk_apps[*]}"
  NODE_GROUP_LABEL="TS" build_node_apps "${chunk_apps[@]}"
elif [ "$single_group" = "false" ] || [ "$group" = "ts" ]; then
  NODE_GROUP_LABEL="TS" build_node_apps "${ts_test_apps[@]}"
fi

if [ "$single_group" = "false" ] || [ "$group" = "effect" ]; then
  NODE_GROUP_LABEL="Effect" build_node_apps "${effect_test_apps[@]}"
fi

if [ -z "$selected_app" ] && [ "$clean_only" = false ] && [ "$check_only" = false ]; then
  if { [ "$single_group" = false ] || [[ "$group" == ts || "$group" == ts-1 ]]; } &&
    ! restore_fixture oplog-processor-js ts; then
    node oplog-processor-js/build.mjs ts
    stage_fixture oplog-processor-js ts
  fi
  if { [ "$single_group" = false ] || [ "$group" = effect ]; } &&
    ! restore_fixture oplog-processor-js effect; then
    node oplog-processor-js/build.mjs effect
    stage_fixture oplog-processor-js effect
  fi
fi

if [ "$single_group" = "false" ] || [ "$group" = "scala" ]; then
  build_sdk_apps "Scala" "${scala_test_apps[@]}"
fi

if [ "$single_group" = "false" ] || [ "$group" = "moonbit" ]; then
  build_sdk_apps "MoonBit" "${moonbit_test_apps[@]}"
fi

if [[ "$group" == go-* ]]; then
  echo "Go chunk $chunk_idx/$GO_CHUNKS: ${chunk_apps[*]}"
  build_go_apps "${chunk_apps[@]}"
elif [ "$single_group" = "false" ] || [ "$group" = "go" ]; then
  build_go_apps "${go_test_apps[@]}"
fi

if [ "$group" = "benchmarks" ]; then
  pushd "tool-streaming" || exit
  if ! restore_fixture tool-streaming benchmark-rust; then
    if should_clean; then
      echo "Cleaning tool-streaming..."
      clean_current_app
    fi
    if [ "$check_only" = true ]; then
      echo "Checking benchmark tool-streaming components..."
      "$GOLEM_CLI" build golem-it:tool-streaming-rust-provider \
        golem-it:tool-streaming-rust-caller --step check --yes
    elif [ "$clean_only" = false ]; then
      echo "Building benchmark tool-streaming components..."
      "$GOLEM_CLI" --preset release build golem-it:tool-streaming-rust-provider \
        golem-it:tool-streaming-rust-caller --yes --skip-check
      cp "$(resolve_target_dir "$PWD/rust-provider")/wasm32-wasip2/release/golem_it_tool_streaming_rust_provider.wasm" \
        ../golem_it_tool_streaming_rust_provider_release.wasm
      cp "$(resolve_target_dir "$PWD/rust-caller")/wasm32-wasip2/release/golem_it_tool_streaming_rust_caller.wasm" \
        ../golem_it_tool_streaming_rust_caller_release.wasm
    fi
    stage_fixture tool-streaming benchmark-rust
  fi
  popd || exit

  pushd "agent-rpc" || exit
  if ! restore_fixture agent-rpc benchmark-rust; then
    if should_clean; then
      echo "Cleaning agent-rpc..."
      clean_current_app
    fi
    if [ "$check_only" = true ]; then
      echo "Checking golem-it:agent-rpc-rust..."
      "$GOLEM_CLI" build golem-it:agent-rpc-rust --step check --yes
    elif [ "$clean_only" = false ]; then
      echo "Building golem-it:agent-rpc-rust..."
      "$GOLEM_CLI" --preset release build golem-it:agent-rpc-rust --yes --skip-check
      cp "$(resolve_target_dir "$PWD/golem-it-agent-rpc-rust")/wasm32-wasip2/release/golem_it_agent_rpc_rust.wasm" \
        ../golem_it_agent_rpc_rust_release.wasm
    fi
    stage_fixture agent-rpc benchmark-rust
  fi
  popd || exit
fi

if [ "$single_group" = "false" ] || [ "$group" = "benchmarks" ]; then
  GOLEM_TS_PRESET=optimized NODE_GROUP_LABEL="benchmark" build_node_apps "${benchmark_apps[@]}"
fi

if [ "$clean_only" = true ] && [ "$clean_failures" -gt 0 ]; then
  echo "Failed to clean ${clean_failures} test component application(s)" >&2
  exit 1
fi
