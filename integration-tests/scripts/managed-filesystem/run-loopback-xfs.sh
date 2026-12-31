#!/usr/bin/env bash
set -euo pipefail

prepare_guest_snapshot() {
  local host_selection=${GOLEM_MANAGED_XFS_SELECTION:?reuse requires GOLEM_MANAGED_XFS_SELECTION}
  local host_digest=${GOLEM_MANAGED_XFS_SELECTION_DIGEST:?reuse requires GOLEM_MANAGED_XFS_SELECTION_DIGEST}
  local executable_checksums=${GOLEM_MANAGED_XFS_EXECUTABLE_CHECKSUMS:?reuse requires GOLEM_MANAGED_XFS_EXECUTABLE_CHECKSUMS}
  if [[ ${host_selection} != /* || ${executable_checksums} != /* || ! ${host_digest} =~ ^sha256:[0-9a-f]{64}$ ]]; then
    echo "managed XFS reuse requires absolute selection/checksum paths and a sha256 manifest digest" >&2
    return 1
  fi
  printf '%s  %s\n' "${host_digest#sha256:}" "${host_selection}" | sha256sum --check --strict - || return
  sha256sum --check --strict "${executable_checksums}" || return

  # Re-resolve the guest loader and libraries, rather than trusting host library identities.
  local guest_snapshot=${work_dir}/guest-snapshot
  "${cargo_test_r}" snapshot --selection "${host_selection}" --out "${guest_snapshot}" \
    --deadline 10m --kill-grace 10s || return
  printf '%s  %s\n' "${host_digest#sha256:}" "${host_selection}" | sha256sum --check --strict - || return
  sha256sum --check --strict "${executable_checksums}" || return
  guest_selection=${guest_snapshot}/selection.json
  guest_selection_digest=$(sha256sum "${guest_selection}") || return
  guest_selection_digest=sha256:${guest_selection_digest%% *}
  # Native staging is root-only. Permit traversal and manifest reads, not writes;
  # executable modes remain exactly as recorded by snapshot.
  chmod 0755 "${guest_snapshot}" "${guest_snapshot}/bin" || return
  chmod 0644 "${guest_selection}" || return
  "${cargo_test_r}" verify --selection "${guest_selection}" --expect-digest "${guest_selection_digest}" \
    --deadline 10m --kill-grace 10s || return

  local report_dir evidence_dir
  report_dir=$(dirname "${executable_checksums}")
  evidence_dir=$(mktemp -d "${report_dir}/guest-snapshot-evidence.XXXXXX") || return
  cp "${guest_selection}" "${evidence_dir}/selection.json" || return
  printf '%s\n' "${guest_selection_digest}" > "${evidence_dir}/selection.digest" || return
  chmod 0755 "${evidence_dir}" || return
  chmod 0644 "${evidence_dir}/selection.json" "${evidence_dir}/selection.digest" || return
  echo "Managed XFS guest selection: ${guest_selection} ${guest_selection_digest}; evidence: ${evidence_dir}"
}

require_exactly_one_passed_test() {
  local result_file=$1
  local filter=$2
  local result_count=0
  local exact_selection_count=0
  local line

  while IFS= read -r line; do
    case ${line} in
      "Running 1 tests") exact_selection_count=$((exact_selection_count + 1)) ;;
      "test result:"*)
        result_count=$((result_count + 1))
        ;;
    esac
  done < "${result_file}"

  if [[ ${result_count} -ne 1 || ${exact_selection_count} -ne 1 ]]; then
    echo "managed XFS selector '${filter}' must run exactly one test; result summaries=${result_count}, exact one-test selections=${exact_selection_count}" >&2
    return 1
  fi
}

verify_context_switch_reduction() {
  local perf_file=$1
  local baseline=$2
  local minimum_reduction_percent=$3
  local context_switches=
  local value unit event rest

  while IFS=, read -r value unit event rest; do
    if [[ ${event} == context-switches ]]; then
      value=${value//[[:space:]]/}
      if [[ ! ${value} =~ ^[0-9]+$ ]]; then
        echo "invalid context-switch count in ${perf_file}: ${value}" >&2
        return 1
      fi
      context_switches=${value}
    fi
  done < "${perf_file}"
  if [[ -z ${context_switches} ]]; then
    echo "missing context-switch count in ${perf_file}" >&2
    return 1
  fi
  if ((context_switches * 100 > baseline * (100 - minimum_reduction_percent))); then
    echo "context switches ${context_switches} did not fall by ${minimum_reduction_percent}% from ${baseline}" >&2
    return 1
  fi
}

run_with_clean_filesystem_benchmark_environment() {
  env \
    -u GOLEM_FILESYSTEM_BENCH_QUICK \
    -u GOLEM_FILESYSTEM_BENCH_SINGLE_AGENT \
    -u GOLEM_FILESYSTEM_PROTOTYPE_EXECUTION \
    -u GOLEM_FILESYSTEM_PROTOTYPE_BLOCKING_PERMITS \
    -u GOLEM_FILESYSTEM_PROTOTYPE_MICRO_OPTIMIZATIONS \
    "$@"
}

validate_binary_control() {
  local name=$1
  local value=$2
  if [[ ${value} != 0 && ${value} != 1 ]]; then
    echo "${name} must be 0 or 1" >&2
    return 1
  fi
}

load_filesystem_isolation_controls() {
  filesystem_disable_root_capability_reuse=${GOLEM_FILESYSTEM_BENCHMARK_DISABLE_ROOT_CAPABILITY_REUSE:-0}
  filesystem_disable_xfs_name_mode_shortcut=${GOLEM_FILESYSTEM_DISABLE_XFS_NAME_MODE_SHORTCUT:-0}
  filesystem_eager_append_coordination=${GOLEM_FILESYSTEM_BENCH_EAGER_APPEND_COORDINATION:-0}
  validate_binary_control GOLEM_FILESYSTEM_BENCHMARK_DISABLE_ROOT_CAPABILITY_REUSE "${filesystem_disable_root_capability_reuse}" || return
  validate_binary_control GOLEM_FILESYSTEM_DISABLE_XFS_NAME_MODE_SHORTCUT "${filesystem_disable_xfs_name_mode_shortcut}" || return
  validate_binary_control GOLEM_FILESYSTEM_BENCH_EAGER_APPEND_COORDINATION "${filesystem_eager_append_coordination}" || return
  filesystem_isolation_environment=(
    "GOLEM_FILESYSTEM_BENCHMARK_DISABLE_ROOT_CAPABILITY_REUSE=${filesystem_disable_root_capability_reuse}"
    "GOLEM_FILESYSTEM_DISABLE_XFS_NAME_MODE_SHORTCUT=${filesystem_disable_xfs_name_mode_shortcut}"
    "GOLEM_FILESYSTEM_BENCH_EAGER_APPEND_COORDINATION=${filesystem_eager_append_coordination}"
  )
}

run_filesystem_workload_command() {
  run_with_clean_filesystem_benchmark_environment \
    "${filesystem_isolation_environment[@]}" \
    "$@"
}

select_filesystem_image_size() {
  local filesystem_benchmark=$1
  local filesystem_workload_benchmark=$2
  local filesystem_native_workload_baseline=$3
  if [[ ${filesystem_benchmark} == true || ${filesystem_workload_benchmark} == true || ${filesystem_native_workload_baseline} == true ]]; then
    printf '%s' 4G
  else
    printf '%s' 1G
  fi
}

check_initial_file_wasm() {
  local initial_file_wasm=$1
  local source
  rebuild_initial_file_wasm=false
  if [[ ${reuse_test_binaries} == 1 ]]; then
    # The restored publication identifies the source; checkout mtimes do not.
    if [[ ! -f ${initial_file_wasm} || ! -s ${initial_file_wasm} ]]; then
      echo "prebuilt initial filesystem component is missing or empty: ${initial_file_wasm}; restore the test component publication" >&2
      return 1
    fi
    echo "Using restored initial filesystem component: ${initial_file_wasm}"
    return 0
  fi
  if [[ ! -f ${initial_file_wasm} ]]; then
    rebuild_initial_file_wasm=true
  else
    shopt -s globstar nullglob
    for source in Cargo.toml \
      Cargo.lock \
      test-components/initial-file-system/Cargo.toml \
      test-components/initial-file-system/Cargo.lock \
      test-components/initial-file-system/golem.yaml \
      test-components/golem-test-components-common.yaml \
      sdks/rust/golem-rust/Cargo.toml \
      sdks/rust/golem-rust/src/**/*.rs \
      sdks/rust/golem-rust/wit/**/*.wit \
      golem-rust-macro/Cargo.toml \
      golem-rust-macro/src/**/*.rs \
      test-components/initial-file-system/src/**/*.rs; do
      if [[ ${source} -nt ${initial_file_wasm} ]]; then
        rebuild_initial_file_wasm=true
        break
      fi
    done
  fi
}

if [[ ${1:-} == --self-test-initial-file-wasm ]]; then
  fixture_dir=$(mktemp -d "${TMPDIR:-/tmp}/golem-managed-xfs-initial-file.XXXXXX")
  trap 'rm -rf "${fixture_dir}"' EXIT
  cd "${fixture_dir}"
  mkdir -p test-components
  fixture=test-components/it_initial_file_system_release.wasm
  printf 'component' > "${fixture}"
  touch -t 202001010000 "${fixture}"
  touch -t 202101010000 Cargo.toml
  reuse_test_binaries=0
  check_initial_file_wasm "${fixture}"
  if [[ ${rebuild_initial_file_wasm} != true ]]; then
    echo "local fixture did not rebuild after a newer source" >&2
    exit 1
  fi
  reuse_test_binaries=1
  check_initial_file_wasm "${fixture}"
  if [[ ${rebuild_initial_file_wasm} != false ]]; then
    echo "prebuilt fixture was invalidated by checkout timestamps" >&2
    exit 1
  fi
  if [[ ! ${fixture} -ot Cargo.toml ]]; then
    echo "prebuilt fixture timestamps were changed instead of reusing the publication" >&2
    exit 1
  fi
  mv "${fixture}" "${fixture}.saved"
  if check_initial_file_wasm "${fixture}" 2>/dev/null; then
    echo "prebuilt mode accepted a missing component" >&2
    exit 1
  fi
  touch "${fixture}"
  if check_initial_file_wasm "${fixture}" 2>/dev/null; then
    echo "prebuilt mode accepted an empty component" >&2
    exit 1
  fi
  rm "${fixture}"
  mkdir "${fixture}"
  if check_initial_file_wasm "${fixture}" 2>/dev/null; then
    echo "prebuilt mode accepted a directory instead of a component" >&2
    exit 1
  fi
  rmdir "${fixture}"
  mv "${fixture}.saved" "${fixture}"
  reuse_test_binaries=0
  touch -t 202201010000 "${fixture}"
  check_initial_file_wasm "${fixture}"
  if [[ ${rebuild_initial_file_wasm} != false ]]; then
    echo "local fixture newer than its sources was rebuilt" >&2
    exit 1
  fi
  rm "${fixture}"
  check_initial_file_wasm "${fixture}"
  if [[ ${rebuild_initial_file_wasm} != true ]]; then
    echo "local mode did not build a missing component" >&2
    exit 1
  fi
  exit 0
fi

if [[ ${1:-} == --self-test-result-guard ]]; then
  guard_fixture_dir=$(mktemp -d /tmp/golem-managed-xfs-result-guard.XXXXXX)
  trap 'rm -rf "${guard_fixture_dir}"' EXIT
  printf '%s\n' 'Running 1 tests' 'test result: ok; 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out' > "${guard_fixture_dir}/one"
  printf '%s\n' 'Running 0 tests' 'test result: ok; 0 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out' > "${guard_fixture_dir}/zero"
  printf '%s\n' 'Running 2 tests' 'test result: ok; 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' > "${guard_fixture_dir}/multiple"
  require_exactly_one_passed_test "${guard_fixture_dir}/one" self-test-one
  if require_exactly_one_passed_test "${guard_fixture_dir}/zero" self-test-zero 2>/dev/null; then
    echo "managed XFS result guard accepted a zero-test result" >&2
    exit 1
  fi
  if require_exactly_one_passed_test "${guard_fixture_dir}/multiple" self-test-multiple 2>/dev/null; then
    echo "managed XFS result guard accepted a multiple-test result" >&2
    exit 1
  fi
  exit 0
fi

if [[ ${1:-} == --self-test-context-switch-gate ]]; then
  gate_fixture_dir=$(mktemp -d /tmp/golem-filesystem-context-switch-gate.XXXXXX)
  trap 'rm -rf "${gate_fixture_dir}"' EXIT
  printf '%s\n' '27729,,context-switches,1.00,100.00' > "${gate_fixture_dir}/pass"
  printf '%s\n' '27730,,context-switches,1.00,100.00' > "${gate_fixture_dir}/fail"
  verify_context_switch_reduction "${gate_fixture_dir}/pass" 554590 95
  if verify_context_switch_reduction "${gate_fixture_dir}/fail" 554590 95 2>/dev/null; then
    echo "context-switch gate accepted a reduction below 95%" >&2
    exit 1
  fi
  exit 0
fi

if [[ ${1:-} == --self-test-image-size ]]; then
  if [[ $(select_filesystem_image_size false false false) != 1G ]]; then
    echo "ordinary managed XFS suite did not select a 1 GiB image" >&2
    exit 1
  fi
  for modes in 'true false false' 'false true false' 'false false true'; do
    read -r benchmark workload native <<< "${modes}"
    if [[ $(select_filesystem_image_size "${benchmark}" "${workload}" "${native}") != 4G ]]; then
      echo "filesystem benchmark mode did not select a 4 GiB image: ${modes}" >&2
      exit 1
    fi
  done
  exit 0
fi

if [[ ${1:-} == --self-test-workload-environment ]]; then
  export GOLEM_FILESYSTEM_BENCH_QUICK=inherited
  export GOLEM_FILESYSTEM_BENCH_SINGLE_AGENT=inherited
  export GOLEM_FILESYSTEM_PROTOTYPE_EXECUTION=inherited
  export GOLEM_FILESYSTEM_PROTOTYPE_BLOCKING_PERMITS=inherited
  export GOLEM_FILESYSTEM_PROTOTYPE_MICRO_OPTIMIZATIONS=inherited
  environment_probe='printf "%s|%s|%s|%s|%s|%s|%s|%s" "${GOLEM_FILESYSTEM_BENCH_QUICK-unset}" "${GOLEM_FILESYSTEM_BENCH_SINGLE_AGENT-unset}" "${GOLEM_FILESYSTEM_PROTOTYPE_EXECUTION-unset}" "${GOLEM_FILESYSTEM_PROTOTYPE_BLOCKING_PERMITS-unset}" "${GOLEM_FILESYSTEM_PROTOTYPE_MICRO_OPTIMIZATIONS-unset}" "${GOLEM_FILESYSTEM_BENCHMARK_DISABLE_ROOT_CAPABILITY_REUSE-unset}" "${GOLEM_FILESYSTEM_DISABLE_XFS_NAME_MODE_SHORTCUT-unset}" "${GOLEM_FILESYSTEM_BENCH_EAGER_APPEND_COORDINATION-unset}"'
  for controls in 'default 0 0 0' 'single 1 0 0' 'single 0 1 0' 'single 0 0 1'; do
    read -r source root_disabled xfs_disabled eager_append <<< "${controls}"
    if [[ ${source} == default ]]; then
      unset GOLEM_FILESYSTEM_BENCHMARK_DISABLE_ROOT_CAPABILITY_REUSE
      unset GOLEM_FILESYSTEM_DISABLE_XFS_NAME_MODE_SHORTCUT
      unset GOLEM_FILESYSTEM_BENCH_EAGER_APPEND_COORDINATION
    else
      export GOLEM_FILESYSTEM_BENCHMARK_DISABLE_ROOT_CAPABILITY_REUSE=${root_disabled}
      export GOLEM_FILESYSTEM_DISABLE_XFS_NAME_MODE_SHORTCUT=${xfs_disabled}
      export GOLEM_FILESYSTEM_BENCH_EAGER_APPEND_COORDINATION=${eager_append}
    fi
    load_filesystem_isolation_controls
    expected_controls="${root_disabled}|${xfs_disabled}|${eager_append}"
    clean=$(run_filesystem_workload_command bash -c "${environment_probe}")
    single=$(run_filesystem_workload_command \
      GOLEM_FILESYSTEM_BENCH_SINGLE_AGENT=1 bash -c "${environment_probe}")
    quick=$(run_filesystem_workload_command \
      GOLEM_FILESYSTEM_BENCH_QUICK=1 bash -c "${environment_probe}")
    if [[ ${clean} != "unset|unset|unset|unset|unset|${expected_controls}" ]]; then
      echo "full workload environment was not sanitized and isolated exactly: ${clean}" >&2
      exit 1
    fi
    if [[ ${single} != "unset|1|unset|unset|unset|${expected_controls}" ]]; then
      echo "single-agent workload environment was not sanitized and isolated exactly: ${single}" >&2
      exit 1
    fi
    if [[ ${quick} != "1|unset|unset|unset|unset|${expected_controls}" ]]; then
      echo "quick diagnostic environment was not sanitized and isolated exactly: ${quick}" >&2
      exit 1
    fi
  done
  for name in \
    GOLEM_FILESYSTEM_BENCHMARK_DISABLE_ROOT_CAPABILITY_REUSE \
    GOLEM_FILESYSTEM_DISABLE_XFS_NAME_MODE_SHORTCUT \
    GOLEM_FILESYSTEM_BENCH_EAGER_APPEND_COORDINATION; do
    if (export "${name}=2"; load_filesystem_isolation_controls) 2>/dev/null; then
      echo "workload isolation control accepted an invalid value: ${name}" >&2
      exit 1
    fi
  done
  exit 0
fi

load_filesystem_isolation_controls

if [[ ${EUID} -ne 0 ]]; then
  echo "run-loopback-xfs.sh must run as root inside a privileged container or VM" >&2
  exit 1
fi

filesystem_benchmark=false
filesystem_workload_benchmark=false
filesystem_native_workload_baseline=false
case ${1:-} in
  --filesystem-benchmark)
    filesystem_benchmark=true
    shift
    ;;
  --filesystem-workload-benchmark)
    filesystem_workload_benchmark=true
    shift
    ;;
  --filesystem-native-workload-baseline)
    filesystem_native_workload_baseline=true
    shift
    ;;
esac
if [[ ${filesystem_benchmark} == true || ${filesystem_workload_benchmark} == true || ${filesystem_native_workload_baseline} == true ]] && [[ $# -ne 0 ]]; then
  echo "filesystem benchmark modes do not accept additional arguments" >&2
  exit 1
fi
filesystem_image_size=$(select_filesystem_image_size \
  "${filesystem_benchmark}" \
  "${filesystem_workload_benchmark}" \
  "${filesystem_native_workload_baseline}")

for command in flock getent losetup mkfs.xfs mount setpriv sha256sum stat tee timeout truncate; do
  if ! command -v "${command}" >/dev/null 2>&1; then
    echo "missing required command: ${command}" >&2
    exit 1
  fi
done

exec 9>/tmp/golem-managed-xfs.lock
if ! flock --wait 10 9; then
  echo "another managed XFS test run is still active" >&2
  exit 1
fi

repo_root=${GOLEM_REPO_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)}
target_dir=${GOLEM_MANAGED_XFS_TARGET_DIR:-${CARGO_TARGET_DIR:-/var/tmp/golem-managed-xfs-target}}
cli_target_dir=${GOLEM_MANAGED_XFS_CLI_TARGET_DIR:-${repo_root}/target/managed-xfs-cli-linux}
clean_build=${GOLEM_MANAGED_XFS_CLEAN:-0}
if [[ ${clean_build} != 0 && ${clean_build} != 1 ]]; then
  echo "GOLEM_MANAGED_XFS_CLEAN must be 0 or 1" >&2
  exit 1
fi
minimum_free_gib=${GOLEM_MANAGED_XFS_MIN_FREE_GIB:-15}
if [[ ! ${minimum_free_gib} =~ ^[0-9]+$ ]]; then
  echo "GOLEM_MANAGED_XFS_MIN_FREE_GIB must be a non-negative integer" >&2
  exit 1
fi
validate_cache_only=${GOLEM_MANAGED_XFS_VALIDATE_CACHE_ONLY:-0}
if [[ ${validate_cache_only} != 0 && ${validate_cache_only} != 1 ]]; then
  echo "GOLEM_MANAGED_XFS_VALIDATE_CACHE_ONLY must be 0 or 1" >&2
  exit 1
fi
reuse_test_binaries=${GOLEM_MANAGED_XFS_REUSE_TEST_BINARIES:-0}
if [[ ${reuse_test_binaries} != 0 && ${reuse_test_binaries} != 1 ]]; then
  echo "GOLEM_MANAGED_XFS_REUSE_TEST_BINARIES must be 0 or 1" >&2
  exit 1
fi
reverse_benchmark_modes=${GOLEM_FILESYSTEM_BENCH_REVERSE_MODES:-0}
if [[ ${reverse_benchmark_modes} != 0 && ${reverse_benchmark_modes} != 1 ]]; then
  echo "GOLEM_FILESYSTEM_BENCH_REVERSE_MODES must be 0 or 1" >&2
  exit 1
fi
cargo_test_r=${GOLEM_MANAGED_XFS_CARGO_TEST_R:-cargo-test-r}
export CARGO_TARGET_DIR=${target_dir}
export CARGO_INCREMENTAL=0
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}
export CARGO_PROFILE_DEV_DEBUG=0
export CARGO_PROFILE_DEV_INCREMENTAL=false
export CARGO_PROFILE_TEST_DEBUG=0
export CARGO_PROFILE_TEST_INCREMENTAL=false
# Match the production runtime and cargo-make executor tests when running binaries directly.
export RUST_MIN_STACK=33554432

run_test() {
  if [[ -n ${SUDO_USER:-} ]]; then
    user_home=$(eval echo "~${SUDO_USER}")
    sudo --user "${SUDO_USER}" --set-home \
      --preserve-env=GOLEM_MANAGED_XFS_TEST_ROOT,GOLEM_REFLINK_XFS_TEST_ROOT,GOLEM_XFS_WITHOUT_REFLINK_TEST_ROOT,GOLEM_MANAGED_XFS_TARGET_DIR,GOLEM_MANAGED_XFS_CLEAN,GOLEM_MANAGED_XFS_MIN_FREE_GIB,CARGO_TARGET_DIR,CARGO_BUILD_JOBS,CARGO_INCREMENTAL,CARGO_PROFILE_DEV_DEBUG,CARGO_PROFILE_DEV_INCREMENTAL,CARGO_PROFILE_TEST_DEBUG,CARGO_PROFILE_TEST_INCREMENTAL \
      env PATH="${user_home}/.cargo/bin:/usr/local/bin:/usr/bin:/bin" "$@"
  else
    "$@"
  fi
}

run_vm_cargo() {
  if [[ -n ${SUDO_USER:-} ]]; then
    user_home=$(eval echo "~${SUDO_USER}")
    sudo --user "${SUDO_USER}" --set-home \
      --preserve-env=GOLEM_MANAGED_XFS_TEST_ROOT,GOLEM_REFLINK_XFS_TEST_ROOT,GOLEM_XFS_WITHOUT_REFLINK_TEST_ROOT,GOLEM_MANAGED_XFS_TARGET_DIR,GOLEM_MANAGED_XFS_CLEAN,GOLEM_MANAGED_XFS_MIN_FREE_GIB,CARGO_TARGET_DIR,CARGO_BUILD_JOBS,CARGO_INCREMENTAL,CARGO_PROFILE_DEV_DEBUG,CARGO_PROFILE_DEV_INCREMENTAL,CARGO_PROFILE_TEST_DEBUG,CARGO_PROFILE_TEST_INCREMENTAL \
      env PATH="${user_home}/.cargo/bin:/usr/local/bin:/usr/bin:/bin" "$@"
  else
    "$@"
  fi
}

clean_cargo_cache_if_needed() {
  local cache_dir=$1
  local cache_name=$2
  local runner=$3
  local available_kib=
  local minimum_free_kib=$((minimum_free_gib * 1024 * 1024))
  local write_probe=${cache_dir}/.golem-managed-xfs-write-probe.$$

  if ! "${runner}" mkdir -p "${cache_dir}" ||
    ! "${runner}" test -w "${cache_dir}" ||
    ! "${runner}" touch "${write_probe}" ||
    ! "${runner}" rm "${write_probe}"; then
    echo "${cache_name} is not writable by its build user: ${cache_dir}" >&2
    echo "Remove or repair that cache directory as its owner, then rerun this script." >&2
    exit 1
  fi
  while read -r _ _ _ available _; do
    if [[ ${available} =~ ^[0-9]+$ ]]; then
      available_kib=${available}
    fi
  done < <(df -Pk "${cache_dir}")
  if [[ -z ${available_kib} ]]; then
    echo "failed to determine free space for ${cache_dir}" >&2
    exit 1
  fi
  if [[ ${clean_build} == 1 || ${available_kib} -lt ${minimum_free_kib} ]]; then
    if [[ ${clean_build} == 0 ]]; then
      echo "Cleaning ${cache_name}: less than ${minimum_free_gib} GiB is available" >&2
    fi
    "${runner}" cargo clean --target-dir "${cache_dir}"
  fi
}

clean_cargo_cache_if_needed "${target_dir}" "managed XFS Cargo cache" run_vm_cargo

if [[ ${validate_cache_only} == 1 ]]; then
  clean_cargo_cache_if_needed "${cli_target_dir}" "managed XFS CLI Cargo cache" run_test
  run_vm_cargo test -w "${target_dir}"
  run_test test -w "${cli_target_dir}"
  exit
fi

# Resolve the user's installation before running snapshot or tests as root.
if ! resolved_cargo_test_r=$(run_vm_cargo bash -c 'command -v "$1"' bash "${cargo_test_r}"); then
  echo "missing required command: ${cargo_test_r}" >&2
  echo "Install cargo-test-r 2.2.15 in the build user's PATH (inside the VM when using Lima)." >&2
  echo "Run as that user: cargo install --locked cargo-test-r --version 2.2.15" >&2
  exit 1
fi
cargo_test_r=${resolved_cargo_test_r}

work_dir=$(mktemp -d /tmp/golem-managed-xfs.XXXXXX)
chmod 0755 "${work_dir}"
loop_devices=()
mount_points=()

cleanup() {
  set +e
  sync
  local index
  for ((index = ${#mount_points[@]} - 1; index >= 0; index--)); do
    if mountpoint -q "${mount_points[index]}"; then
      umount "${mount_points[index]}"
    fi
  done
  for ((index = ${#loop_devices[@]} - 1; index >= 0; index--)); do
    losetup --detach "${loop_devices[index]}"
  done
  rm -rf "${work_dir}"
}
trap cleanup EXIT INT TERM

# Makes the XFS image `name` of `size` in the work directory with the mkfs.xfs options that follow
# the mount options, and mounts it at ${work_dir}/${name}. Each loop device and mount point is
# recorded before the next step, so a failure still lets `cleanup` undo what was made.
mount_xfs_volume() {
  local name=$1
  local size=$2
  local mount_options=$3
  shift 3
  local image=${work_dir}/${name}.img
  local mount_point=${work_dir}/${name}
  local loop_device
  truncate --size "${size}" "${image}"
  loop_device=$(losetup --find --show "${image}")
  loop_devices+=("${loop_device}")
  mkfs.xfs -f "$@" "${loop_device}"
  mkdir -p "${mount_point}"
  mount -t xfs -o "${mount_options}" "${loop_device}" "${mount_point}"
  mount_points+=("${mount_point}")
}

# Gives the root of a mounted volume to the user that started sudo, who runs the tests of XFS
# storage without project quotas, with write permission for that user only.
give_volume_to_test_user() {
  local mount_point=$1
  if [[ -n ${SUDO_UID:-} && -n ${SUDO_GID:-} ]]; then
    chown "${SUDO_UID}:${SUDO_GID}" "${mount_point}"
  fi
  chmod 0755 "${mount_point}"
}

mount_point=${work_dir}/mount
mount_xfs_volume mount "${filesystem_image_size}" prjquota -m reflink=1 -n ftype=1
chmod 0777 "${mount_point}"
if [[ -n ${SUDO_UID:-} && -n ${SUDO_GID:-} ]]; then
  chown "${SUDO_UID}:${SUDO_GID}" "${mount_point}"
fi

# XFS with reflink and without project quotas. The stripe unit moves the root inode away from
# inode 128, so the mount-root check is tested on a root with another inode number.
reflink_mount_point=${work_dir}/reflink
mount_xfs_volume reflink 1G noquota -m reflink=1 -n ftype=1 -d su=256k,sw=1
give_volume_to_test_user "${reflink_mount_point}"
reflink_root_inode=$(stat -c %i "${reflink_mount_point}")
if [[ ${reflink_root_inode} == 128 ]]; then
  echo "the reflink XFS test volume must have a root inode other than 128" >&2
  exit 1
fi

# XFS without reflink, for the startup refusal. 300 MiB is above the 300 MB minimum of mkfs.xfs.
without_reflink_mount_point=${work_dir}/without-reflink
mount_xfs_volume without-reflink 300M noquota -m reflink=0 -n ftype=1
give_volume_to_test_user "${without_reflink_mount_point}"

export GOLEM_MANAGED_XFS_TEST_ROOT=${mount_point}
export GOLEM_REFLINK_XFS_TEST_ROOT=${reflink_mount_point}
export GOLEM_XFS_WITHOUT_REFLINK_TEST_ROOT=${without_reflink_mount_point}
cd "${repo_root}"

build_test_binaries() {
  local cargo_profile_args=()
  local cargo_profile_dir=debug
  if [[ ${filesystem_benchmark} == true || ${filesystem_workload_benchmark} == true || ${filesystem_native_workload_baseline} == true ]]; then
    cargo_profile_args=(--profile benchmarks)
    cargo_profile_dir=benchmarks
  fi
  echo "Building managed XFS test binaries with profile ${cargo_profile_dir} and ${CARGO_BUILD_JOBS:-default} Cargo jobs" >&2
  local build_messages=${work_dir}/cargo-test-artifacts.jsonl
  local cargo_metadata=${work_dir}/cargo-metadata.json
  local lib_decoy=${target_dir}/${cargo_profile_dir}/deps/golem_worker_executor-stale-decoy
  local integration_decoy=${target_dir}/${cargo_profile_dir}/deps/integration-stale-decoy
  run_vm_cargo mkdir -p "${target_dir}/${cargo_profile_dir}/deps"
  run_vm_cargo touch -t 203801010000 "${lib_decoy}" "${integration_decoy}"
  run_vm_cargo chmod 0755 "${lib_decoy}" "${integration_decoy}"
  local build_command=(
    timeout --kill-after=30s 20m cargo test
    "${cargo_profile_args[@]}"
    -p golem-worker-executor
    -p golem-worker-executor-tests
    --lib
    --test integration
    --no-run
    --message-format=json-render-diagnostics
  )
  if ! run_vm_cargo "${build_command[@]}" > "${build_messages}"; then
    echo "Initial clean build failed; retrying once with completed dependencies" >&2
    if ! run_vm_cargo "${build_command[@]}" > "${build_messages}"; then
      run_vm_cargo rm -f "${lib_decoy}" "${integration_decoy}"
      return 1
    fi
  fi

  lib_test_binary=
  integration_test_binary=
  if ! run_vm_cargo cargo metadata --no-deps --format-version 1 > "${cargo_metadata}" ||
    ! lib_test_binary=$(run_vm_cargo "${cargo_test_r}" list \
      --cargo-messages "${build_messages}" --cargo-metadata "${cargo_metadata}" \
      --package golem-worker-executor --binary-id golem-worker-executor \
      --expect-count 1 --output executable-path --deadline 10m --kill-grace 10s) ||
    ! integration_test_binary=$(run_vm_cargo "${cargo_test_r}" list \
      --cargo-messages "${build_messages}" --cargo-metadata "${cargo_metadata}" \
      --package golem-worker-executor-tests --binary-id golem-worker-executor-tests::integration \
      --expect-count 1 --output executable-path --deadline 10m --kill-grace 10s); then
    run_vm_cargo rm -f "${lib_decoy}" "${integration_decoy}"
    return 1
  fi
  run_vm_cargo rm -f "${lib_decoy}" "${integration_decoy}"
  if [[ -z ${lib_test_binary} || -z ${integration_test_binary} ]]; then
    echo "cargo did not emit both managed XFS test executables" >&2
    return 1
  fi
  if [[ ${lib_test_binary} == "${lib_decoy}" || ${integration_test_binary} == "${integration_decoy}" ]]; then
    echo "Cargo artifact selection accepted a stale decoy executable" >&2
    return 1
  fi
}

privileged_test_sequence=0

run_and_verify_privileged_test() {
  local result_file=$1
  local filter=$2
  shift 2

  set +e
  "$@" 2>&1 | tee "${result_file}"
  local status=$?
  set -e
  if [[ ${status} -ne 0 ]]; then
    echo "managed XFS selector '${filter}' command failed with status ${status}" >&2
    return "${status}"
  fi
  require_exactly_one_passed_test "${result_file}" "${filter}"
}

run_privileged_test() {
  run_selected_test privileged "$@"
}

# Runs a test as the user that started sudo, with no capabilities and no way to gain any, so the
# tests of XFS storage without project quotas show that the mode needs no privilege.
run_unprivileged_test() {
  run_selected_test unprivileged "$@"
}

run_selected_test() {
  local privilege=$1
  local target=$2
  local selected=$3
  local filter=$4
  privileged_test_sequence=$((privileged_test_sequence + 1))
  local result_file=${work_dir}/privileged-test-${privileged_test_sequence}.result
  local runner=()
  if [[ ${privilege} == unprivileged ]]; then
    if [[ -z ${SUDO_UID:-} || -z ${SUDO_GID:-} ]]; then
      echo "unprivileged XFS selector '${filter}' needs SUDO_UID and SUDO_GID: run the script through sudo" >&2
      return 1
    fi
    local user_home
    user_home=$(getent passwd "${SUDO_UID}" | cut -d: -f6)
    runner=(
      setpriv --reuid="${SUDO_UID}" --regid="${SUDO_GID}" --clear-groups
      --inh-caps=-all --bounding-set=-all --no-new-privs
      env HOME="${user_home}" PATH="${user_home}/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
    )
  fi

  if [[ ${reuse_test_binaries} == 1 ]]; then
    local target_args=(--selection "${guest_selection}" --expect-digest "${guest_selection_digest}")
    if [[ ${target} == integration ]]; then
      target_args+=(--package golem-worker-executor-tests --test integration)
    else
      target_args+=(--package golem-worker-executor --lib)
    fi
    run_and_verify_privileged_test "${result_file}" "${filter}" \
      timeout --kill-after=30s 5m \
      "${runner[@]}" \
      "${cargo_test_r}" run "${target_args[@]}" \
      --deadline 5m --kill-grace 10s \
      "${filter}" -- --exact --include-ignored --nocapture --report-time
    return
  fi

  local capable_binary=${work_dir}/${target}-capable
  cp "${selected}" "${capable_binary}"
  chmod 0755 "${capable_binary}"
  if [[ ${target} == integration ]]; then
    (
      cd "${repo_root}/golem-worker-executor-tests"
      run_and_verify_privileged_test "${result_file}" "${filter}" \
        timeout --kill-after=30s 5m \
        "${runner[@]}" \
        "${capable_binary}" "${filter}" --exact --include-ignored --nocapture --report-time
    )
  else
    run_and_verify_privileged_test "${result_file}" "${filter}" \
      timeout --kill-after=30s 5m \
      "${runner[@]}" \
      "${capable_binary}" "${filter}" --exact --include-ignored --nocapture --report-time
  fi
}

run_filesystem_benchmark() {
  local mode=$1
  local selected=$2
  local filter=wasi::linux::filesystem_guest_latency_benchmark
  local capable_binary=${work_dir}/integration-benchmark-${mode}
  local result_file=${work_dir}/filesystem-benchmark-${mode}.result
  local perf_file=${work_dir}/filesystem-benchmark-${mode}.perf
  local strace_file=${work_dir}/filesystem-benchmark-${mode}.strace
  local strace_result=${work_dir}/filesystem-benchmark-${mode}-strace.result

  cp "${selected}" "${capable_binary}"
  chmod 0755 "${capable_binary}"
  (
    cd "${repo_root}/golem-worker-executor-tests"
    run_and_verify_privileged_test "${result_file}" "${filter}" \
      env GOLEM_FILESYSTEM_BENCH_MODE="${mode}" \
      timeout --kill-after=30s 30m \
      perf stat -x, -o "${perf_file}" \
      -e task-clock,context-switches,cpu-migrations,page-faults \
      -- "${capable_binary}" "${filter}" --exact --include-ignored --nocapture --report-time
  )
  echo "FILESYSTEM_BENCHMARK_PERF mode=${mode}"
  while IFS= read -r line; do
    echo "${line}"
  done < "${perf_file}"

  if command -v strace >/dev/null 2>&1; then
    (
      cd "${repo_root}/golem-worker-executor-tests"
      run_and_verify_privileged_test "${strace_result}" "${filter}" \
        env GOLEM_FILESYSTEM_BENCH_MODE="${mode}" GOLEM_FILESYSTEM_BENCH_QUICK=1 \
        timeout --kill-after=30s 10m \
        strace -f -c -o "${strace_file}" \
        "${capable_binary}" "${filter}" --exact --include-ignored --nocapture --report-time
    )
    echo "FILESYSTEM_BENCHMARK_STRACE mode=${mode}"
    while IFS= read -r line; do
      echo "${line}"
    done < "${strace_file}"
  else
    echo "strace is unavailable; skipping syscall counts for mode=${mode}" >&2
  fi
}

run_filesystem_workload_benchmark() {
  local mode=$1
  local selected=$2
  local filter=services::agent_filesystem::lifecycle::workload_benchmark::filesystem_workload_benchmark
  local capable_binary=${work_dir}/lib-workload-benchmark-${mode}
  local result_file=${work_dir}/filesystem-workload-benchmark-${mode}.result
  local perf_file=${work_dir}/filesystem-workload-benchmark-${mode}.perf
  local single_agent_result=${work_dir}/filesystem-workload-benchmark-${mode}-single-agent.result
  local single_agent_perf=${work_dir}/filesystem-workload-benchmark-${mode}-single-agent.perf
  local strace_file=${work_dir}/filesystem-workload-benchmark-${mode}.strace
  local strace_result=${work_dir}/filesystem-workload-benchmark-${mode}-strace.result

  cp "${selected}" "${capable_binary}"
  chmod 0755 "${capable_binary}"
  run_and_verify_privileged_test "${result_file}" "${filter}" \
    run_filesystem_workload_command \
    GOLEM_FILESYSTEM_BENCH_MODE="${mode}" \
    timeout --kill-after=30s 30m \
    perf stat -x, -o "${perf_file}" \
    -e task-clock,context-switches,cpu-migrations,page-faults \
    -- "${capable_binary}" "${filter}" --exact --include-ignored --nocapture --report-time
  echo "FILESYSTEM_WORKLOAD_BENCHMARK_PERF mode=${mode}"
  while IFS= read -r line; do
    echo "${line}"
  done < "${perf_file}"

  if [[ ${mode} == managed ]]; then
    run_and_verify_privileged_test "${single_agent_result}" "${filter}" \
      run_filesystem_workload_command \
      GOLEM_FILESYSTEM_BENCH_MODE="${mode}" GOLEM_FILESYSTEM_BENCH_SINGLE_AGENT=1 \
      timeout --kill-after=30s 30m \
      perf stat -x, -o "${single_agent_perf}" \
      -e task-clock,context-switches,cpu-migrations,page-faults \
      -- "${capable_binary}" "${filter}" --exact --include-ignored --nocapture --report-time
    verify_context_switch_reduction "${single_agent_perf}" 554590 95
    echo "FILESYSTEM_WORKLOAD_BENCHMARK_SINGLE_AGENT_PERF mode=${mode}"
    while IFS= read -r line; do
      echo "${line}"
    done < "${single_agent_perf}"
  fi

  if command -v strace >/dev/null 2>&1; then
    run_and_verify_privileged_test "${strace_result}" "${filter}" \
      run_filesystem_workload_command \
      GOLEM_FILESYSTEM_BENCH_MODE="${mode}" GOLEM_FILESYSTEM_BENCH_QUICK=1 \
      timeout --kill-after=30s 10m \
      strace -f -c -o "${strace_file}" \
      "${capable_binary}" "${filter}" --exact --include-ignored --nocapture --report-time
    echo "FILESYSTEM_WORKLOAD_BENCHMARK_STRACE mode=${mode}"
    while IFS= read -r line; do
      echo "${line}"
    done < "${strace_file}"
  else
    echo "strace is unavailable; skipping filesystem workload syscall counts for mode=${mode}" >&2
  fi
}

run_filesystem_native_workload_baseline() {
  local selected=$1
  local filter=services::agent_filesystem::lifecycle::workload_benchmark::filesystem_native_workload_baseline
  local capable_binary=${work_dir}/lib-native-workload-baseline
  local result_file=${work_dir}/filesystem-native-workload-baseline.result
  local perf_file=${work_dir}/filesystem-native-workload-baseline.perf

  cp "${selected}" "${capable_binary}"
  chmod 0755 "${capable_binary}"
  run_and_verify_privileged_test "${result_file}" "${filter}" \
    timeout --kill-after=30s 10m \
    perf stat -x, -o "${perf_file}" \
    -e task-clock,context-switches,cpu-migrations,page-faults \
    -- "${capable_binary}" "${filter}" --exact --include-ignored --nocapture --report-time
  echo "FILESYSTEM_NATIVE_WORKLOAD_BASELINE_PERF"
  while IFS= read -r line; do
    echo "${line}"
  done < "${perf_file}"
}

if [[ $# -gt 0 ]]; then
  run_test "$@"
  exit
fi

if [[ ${filesystem_workload_benchmark} == false && ${filesystem_native_workload_baseline} == false ]]; then
  initial_file_wasm=test-components/it_initial_file_system_release.wasm
  check_initial_file_wasm "${initial_file_wasm}"
  if [[ ${rebuild_initial_file_wasm} == true ]]; then
    clean_cargo_cache_if_needed "${cli_target_dir}" "managed XFS CLI Cargo cache" run_test
    run_test env CARGO_TARGET_DIR="${cli_target_dir}" cargo build -p golem-cli
    (
      cd test-components/initial-file-system
      run_test env CARGO_TARGET_DIR="${cli_target_dir}" \
        "${cli_target_dir}/debug/golem-cli" --preset release build --yes --skip-check
      run_test env CARGO_TARGET_DIR="${cli_target_dir}" \
        "${cli_target_dir}/debug/golem-cli" --preset release exec copy
    )
  fi
fi

lib_test_binary=
integration_test_binary=
if [[ ${reuse_test_binaries} == 0 ]]; then
  build_test_binaries
else
  prepare_guest_snapshot
fi

if [[ ${filesystem_benchmark} == true || ${filesystem_workload_benchmark} == true || ${filesystem_native_workload_baseline} == true ]]; then
  if ! command -v perf >/dev/null 2>&1; then
    echo "missing required command for filesystem benchmark: perf" >&2
    exit 1
  fi
  if [[ ${reuse_test_binaries} == 1 ]]; then
    echo "filesystem benchmark does not support GOLEM_MANAGED_XFS_REUSE_TEST_BINARIES=1" >&2
    exit 1
  fi
  if [[ ${filesystem_benchmark} == true || ${filesystem_workload_benchmark} == true ]]; then
    benchmark_modes=(managed managed-unmetered unmanaged)
    if [[ ${reverse_benchmark_modes} == 1 ]]; then
      benchmark_modes=(unmanaged managed-unmetered managed)
    fi
  fi
  if [[ ${filesystem_benchmark} == true ]]; then
    for mode in "${benchmark_modes[@]}"; do
      run_filesystem_benchmark "${mode}" "${integration_test_binary}"
    done
  fi
  if [[ ${filesystem_benchmark} == true || ${filesystem_workload_benchmark} == true ]]; then
    for mode in "${benchmark_modes[@]}"; do
      run_filesystem_workload_benchmark "${mode}" "${lib_test_binary}"
    done
  fi
  run_filesystem_native_workload_baseline "${lib_test_binary}"
  exit
fi

run_privileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::sandbox::host_adapter::sandbox_provisioning::managed::tests::managed_xfs_sandbox_filesystem_owns_allocation_limits_and_cleanup

run_privileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::sandbox::host_adapter::sandbox_provisioning::managed::tests::managed_xfs_scratch_of_a_tool_counts_against_the_limits_of_the_agent_until_its_removal

run_privileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::sandbox::host_adapter::tree_copy::tests::native::xfs::managed_xfs_copy_contents_shares_extents_and_charges_no_agent_quota

run_privileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::sandbox::host_adapter::tree_copy::tests::native::xfs::managed_xfs_write_after_copy_contents_consumes_one_cow_extent

run_privileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::sandbox::host_adapter::tree_copy::tests::native::xfs::managed_xfs_seed_charges_the_project_and_follows_the_placement

run_privileged_test \
  lib \
  "${lib_test_binary}" \
  services::agent_filesystem::lifecycle::tests::managed_xfs::managed_xfs_allocated_bytes_flow_through_resource_billing

run_privileged_test \
  lib \
  "${lib_test_binary}" \
  services::agent_filesystem::lifecycle::tests::managed_xfs::managed_xfs_lifecycle_installs_limits_and_deletes_verified

run_privileged_test \
  lib \
  "${lib_test_binary}" \
  services::agent_filesystem_snapshots::tests::native_pressure::linux::managed_xfs_a_volume_below_the_pressure_target_admits_no_periodic_upload

run_privileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem_pressure::tests::linux::managed_xfs_reobserves_fresh_space_after_verified_deletion

run_privileged_test \
  integration \
  "${integration_test_binary}" \
  wasi::linux::p2_p3_quota_classification_on_managed_xfs

run_privileged_test \
  integration \
  "${integration_test_binary}" \
  tool_streaming::private_directories::managed_xfs_quota_does_not_count_scratch_after_a_failed_removal

run_privileged_test \
  integration \
  "${integration_test_binary}" \
  tool_streaming::private_directories::managed_xfs_scratch_of_overlapping_tools_shares_the_quota_of_the_agent

run_privileged_test \
  integration \
  "${integration_test_binary}" \
  wasi::linux::managed_xfs_physical_pressure_unloads_loaded_idle_and_retries_safe_write

run_privileged_test \
  integration \
  "${integration_test_binary}" \
  wasi::linux::managed_xfs_resource_billing_survives_idle_and_replay

# Keep each native storage interruption case explicit: the selector check rejects missing tests.
for interruption_test in \
  host::sleep::p2::storage::durable_p2_sleep_managed_xfs_storage_quota \
  host::sleep::p2::storage::ephemeral_p2_sleep_managed_xfs_storage_quota \
  host::sleep::p3::storage::durable_p3_sleep_managed_xfs_storage_quota \
  host::sleep::p3::storage::ephemeral_p3_sleep_managed_xfs_storage_quota \
  host::rpc::storage::durable_rpc_managed_xfs_storage_quota \
  host::rpc::storage::ephemeral_rpc_managed_xfs_storage_quota \
  host::p2::tcp::poll::storage::durable_p2_block_managed_xfs_storage_quota \
  host::p2::tcp::poll::storage::ephemeral_p2_block_managed_xfs_storage_quota \
  host::p2::tcp::multi_poll::storage::durable_p2_multi_poll_managed_xfs_storage_quota \
  host::p2::tcp::multi_poll::storage::ephemeral_p2_multi_poll_managed_xfs_storage_quota \
  host::p2::tcp::input::storage::durable_p2_blocking_read_managed_xfs_storage_quota \
  host::p2::tcp::input::storage::ephemeral_p2_blocking_read_managed_xfs_storage_quota \
  host::p2::tcp::input::storage::durable_p2_blocking_skip_managed_xfs_storage_quota \
  host::p2::tcp::input::storage::ephemeral_p2_blocking_skip_managed_xfs_storage_quota \
  host::p2::tcp::input::storage::durable_p2_blocking_splice_managed_xfs_storage_quota \
  host::p2::tcp::input::storage::ephemeral_p2_blocking_splice_managed_xfs_storage_quota \
  host::p2::tcp::input::cross_socket::storage::durable_p2_cross_socket_splice_managed_xfs_storage_quota \
  host::p2::tcp::input::cross_socket::storage::ephemeral_p2_cross_socket_splice_managed_xfs_storage_quota \
  host::p2::tcp::input::repeated_stop::durable_claimed_quota_stop_preserves_reason_after_policy_update \
  host::p2::tcp::input::repeated_stop::ephemeral_claimed_quota_stop_preserves_reason_after_policy_update \
  host::p2::tcp::input::repeated_stop::durable_claimed_user_stop_preserves_reason_after_policy_update \
  host::p2::tcp::input::repeated_stop::ephemeral_claimed_user_stop_preserves_reason_after_policy_update \
  host::p3::udp::storage::durable_p3_udp_receive_managed_xfs_storage_quota \
  host::p3::udp::storage::ephemeral_p3_udp_receive_managed_xfs_storage_quota \
  host::p3::promise::storage::durable_p3_promise_managed_xfs_storage_quota \
  host::p3::promise::storage::ephemeral_p3_promise_managed_xfs_storage_quota \
  host::p3::http::headers::storage::durable_p3_http_headers_managed_xfs_storage_quota \
  host::p3::http::headers::storage::ephemeral_p3_http_headers_managed_xfs_storage_quota \
  host::p3::http::body::storage::durable_p3_http_body_managed_xfs_storage_quota \
  host::p3::http::body::storage::ephemeral_p3_http_body_managed_xfs_storage_quota \
  host::websocket::storage::durable_websocket_receive_managed_xfs_storage_quota \
  host::websocket::storage::ephemeral_websocket_receive_managed_xfs_storage_quota \
  host::websocket::handshake::storage::durable_websocket_handshake_managed_xfs_storage_quota \
  host::websocket::handshake::storage::ephemeral_websocket_handshake_managed_xfs_storage_quota \
  host::websocket::pool::storage::durable_websocket_initial_pool_managed_xfs_storage_quota \
  host::websocket::pool::storage::ephemeral_websocket_initial_pool_managed_xfs_storage_quota \
  host::websocket::reader_lock::storage::durable_websocket_reader_lock_stop_only_managed_xfs_storage_quota \
  host::websocket::reader_lock::storage::ephemeral_websocket_reader_lock_stop_only_managed_xfs_storage_quota \
  host::websocket::timed_receive::storage::durable_websocket_timed_receive_managed_xfs_storage_quota \
  host::websocket::timed_receive::storage::ephemeral_websocket_timed_receive_managed_xfs_storage_quota \
  host::websocket::reconnect_handshake::storage::durable_websocket_reconnect_handshake_receive_managed_xfs_storage_quota \
  host::websocket::reconnect_handshake::storage::durable_websocket_reconnect_handshake_close_managed_xfs_storage_quota \
  host::websocket::reconnect_pool::storage::durable_websocket_reconnect_pool_receive_managed_xfs_storage_quota \
  host::websocket::reconnect_pool::storage::durable_websocket_reconnect_pool_close_managed_xfs_storage_quota \
  metering::storage::linux::durable_pending_managed_xfs_storage_suspends_and_recovers \
  metering::storage::linux::ephemeral_pending_managed_xfs_storage_fails_with_matching_resource_error \
  metering::storage::linux::nonmatching::durable_pending_nonmatching_managed_xfs_storage_remains_running \
  metering::storage::linux::nonmatching::ephemeral_pending_nonmatching_managed_xfs_storage_remains_running
do
  run_privileged_test integration "${integration_test_binary}" "api::interruption::${interruption_test}"
done

run_privileged_test \
  integration \
  "${integration_test_binary}" \
  filesystem_snapshots::linux::managed_xfs_restart_from_a_snapshot_gives_the_tree_of_a_full_replay

run_privileged_test \
  integration \
  "${integration_test_binary}" \
  filesystem_snapshots::linux::managed_xfs_manual_update_brings_the_files_into_the_target_revision

run_privileged_test \
  integration \
  "${integration_test_binary}" \
  wasi::linux::filesystem_downgrade_blocks_guest_until_limit_recovers

run_unprivileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::sandbox::host_adapter::tree_copy::tests::native::root_retirement::an_empty_standard_seed_succeeds_after_root_retirement

run_unprivileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::sandbox::host_adapter::tree_copy::tests::linux_batch::linux_volume_seed_batch_uses_the_root_path_without_root_admission

run_unprivileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::sandbox::host_adapter::tree_copy::tests::native::xfs::reflink_xfs_copy_contents_and_seed_share_extents

run_unprivileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::volume::xfs::tests::xfs_without_reflink_is_refused_at_startup

run_unprivileged_test \
  lib \
  "${lib_test_binary}" \
  services::agent_filesystem::executor_directories::tests::linux::reflink_xfs_a_provision_dropped_while_its_setup_is_queued_keeps_its_root_until_the_setup_ends

run_unprivileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::volume::xfs::tests::reflink_xfs_refuses_a_volume_with_project_quota_accounting

run_unprivileged_test \
  lib \
  "${lib_test_binary}" \
  filesystem::volume::xfs::tests::reflink_xfs_refuses_a_root_with_a_project_identity

run_unprivileged_test \
  lib \
  "${lib_test_binary}" \
  services::agent_filesystem::executor_directories::tests::linux::xfs_directory_checks::reflink_xfs_refuses_a_host_directory_with_a_project_identity

run_unprivileged_test \
  integration \
  "${integration_test_binary}" \
  filesystem_snapshots::linux::reflink_xfs_restart_from_a_snapshot_gives_the_tree_of_a_full_replay

run_unprivileged_test \
  lib \
  "${lib_test_binary}" \
  services::agent_filesystem_snapshots::tests::native_pressure::linux::reflink_xfs_a_volume_below_the_pressure_target_admits_no_periodic_upload

run_unprivileged_test \
  integration \
  "${integration_test_binary}" \
  filesystem_snapshots::linux::reflink_xfs_with_filesystem_metering_fails_at_startup

run_unprivileged_test \
  integration \
  "${integration_test_binary}" \
  wasi::linux::reflink_xfs_physical_pressure_unloads_loaded_idle_and_retries_safe_write
