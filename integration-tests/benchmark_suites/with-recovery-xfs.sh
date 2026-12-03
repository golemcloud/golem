#!/usr/bin/env bash
set -euo pipefail

if [[ ${GITHUB_ACTIONS:-} != true || $(uname -s) != Linux || $# == 0 ]]; then
  echo 'Run this wrapper on an authorized Linux GitHub Actions benchmark runner.' >&2
  exit 1
fi

work=$(mktemp -d "${RUNNER_TEMP:?}/golem-recovery-xfs.XXXXXXXX")
root=$work/mount
mkdir "$root"
cleanup() {
  if mountpoint -q "$root"; then
    sudo umount "$root" || return
  fi
  rm -rf -- "$work"
}
trap cleanup EXIT

truncate --size 2G "$work/disk.img"
mkfs.xfs -f -m reflink=1 -n ftype=1 "$work/disk.img"
sudo mount -t xfs -o loop,noquota "$work/disk.img" "$root"
sudo chown "$(id -u):$(id -g)" "$root"
dd if=/dev/urandom of="$root/.reflink-source" bs=4096 count=1 status=none
cp --reflink=always "$root/.reflink-source" "$root/.reflink-clone"
cmp "$root/.reflink-source" "$root/.reflink-clone"
rm "$root/.reflink-source" "$root/.reflink-clone"

# The benchmark's existing blob root stores the durable snapshot repository outside this mount.
GOLEM_BENCHMARK_REFLINK_XFS_ROOT="$root" "$@"
