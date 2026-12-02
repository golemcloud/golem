#!/usr/bin/env bash
# Prepares a Go SDK release: creates the release commit and the three Go module tags locally.
#
# Usage: scripts/release-go-sdk.sh <version> [<approved-commit>]
#   version          the release version without the leading `v`, for example 0.1.3
#   approved-commit  the commit to release (default: HEAD)
#
# Git does not track the Go SDK's generated WIT bindings (sdks/go/golem/internal/wit), but
# proxy.golang.org builds a module from the files of its tagged commit. So this script
# generates the bindings in a temporary worktree of the approved commit and commits them on
# top of it. Only the Go module tags point to that commit; no branch contains it, so the
# script tags it at once. When the approved commit already tracks the bindings (an older
# maintenance branch), the script tags the approved commit.
#
# The script does not push anything. It verifies the tagged tree from `git archive`, because
# a pushed Go module version is permanent, and deletes the tags when the check fails.
set -euo pipefail

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
  echo "usage: $0 <version> [<approved-commit>]" >&2
  exit 2
fi
version="$1"
approved="$(git rev-parse --verify "${2:-HEAD}^{commit}")"
# Go ignores tags with build metadata (+...), so only a pre-release suffix is allowed.
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "version must look like 0.1.3 or 0.1.3-rc.1, without the leading v: $version" >&2
  exit 2
fi
modules=(core golem bridge)
tags=()
for module in "${modules[@]}"; do
  tags+=("sdks/go/$module/v$version")
done

repo="$(git rev-parse --show-toplevel)"
for tag in "${tags[@]}"; do
  if git -C "$repo" rev-parse --verify --quiet "refs/tags/$tag" >/dev/null; then
    echo "tag $tag already exists" >&2
    exit 1
  fi
done

for module in golem bridge; do
  go_mod="$(git -C "$repo" show "$approved:sdks/go/$module/go.mod")"
  if ! [[ "$go_mod" =~ (^|$'\n')[[:space:]]*(require[[:space:]]+)?github\.com/golemcloud/golem/sdks/go/core\ v${version//./\\.}($'\n'|$) ]]; then
    echo "sdks/go/$module/go.mod at $approved must require sdks/go/core v$version" >&2
    exit 1
  fi
done

work="$(mktemp -d)"
cleanup() {
  git -C "$repo" worktree remove --force "$work/tree" >/dev/null 2>&1 || true
  git -C "$repo" worktree prune
  rm -rf "$work"
}
trap cleanup EXIT

# Repository hooks are not part of the release, so the commands below run without them.
no_hooks=(-c core.hooksPath=/dev/null)
if [ -n "$(git -C "$repo" ls-tree -r --name-only "$approved" -- sdks/go/golem/internal/wit)" ]; then
  echo "The approved commit already tracks the generated bindings; releasing it as it is."
  release="$approved"
else
  git "${no_hooks[@]}" -C "$repo" worktree add --detach "$work/tree" "$approved" >/dev/null
  # The SDK's wit/ copy is tracked and checked by check-wit, so the wit task is not needed.
  (cd "$work/tree" && cargo make --disable-check-for-updates --skip-tasks '^wit$' generate-sdk-go-bindings)
  git -C "$work/tree" add --force sdks/go/golem/internal/wit
  git "${no_hooks[@]}" -C "$work/tree" commit --quiet --no-verify -m "Go SDK v$version with generated WIT bindings"
  release="$(git -C "$work/tree" rev-parse HEAD)"
fi

for tag in "${tags[@]}"; do
  git -C "$repo" tag "$tag" "$release"
done

# Checks what the tags point to, not $release, so tagging the wrong commit fails here.
verify_tags() {
  local tag
  for tag in "${tags[@]}"; do
    if ! git -C "$repo" cat-file -e "$tag:sdks/go/golem/internal/wit/.wit-inputs" 2>/dev/null; then
      echo "tag $tag points to a commit without the generated bindings" >&2
      return 1
    fi
  done
  # `set -e` does not apply inside an `if` condition, so the steps are chained.
  mkdir "$work/archive" &&
    git -C "$repo" archive "sdks/go/golem/v$version" sdks/go | tar -x -C "$work/archive" &&
    (cd "$work/archive/sdks/go/golem" && GOWORK=off GOFLAGS='' GOOS=wasip1 GOARCH=wasm go build ./...)
}
if ! verify_tags; then
  git -C "$repo" tag -d "${tags[@]}" >/dev/null
  echo "Deleted the tags because the tagged tree does not build with its bindings." >&2
  exit 1
fi

echo
echo "Release commit $release builds from its committed files and has these local tags:"
printf '  %s\n' "${tags[@]}"
echo
echo "Push them with:"
echo "  git push origin ${tags[*]}"
echo "Or delete them with:"
echo "  git tag -d ${tags[*]}"
