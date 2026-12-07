#!/usr/bin/env bash
# Deletes the cargo caches of the main branch that a newer key has superseded, keeping the newest
# entry of each task and platform. A dependency or toolchain change gives the cargo caches a new
# key, and without this the old generation holds a share of the repository's cache quota until it
# idles out, pushing the Nix build cache out. With --dry-run, only lists what it would delete.
set -euo pipefail

# Cargo cache keys end in hashes of the toolchain and the lockfiles; the part before them names the
# task and platform.
KEY_PREFIX='cargo-'

main() {
  local dry_run=false
  if [[ ${1:-} == --dry-run ]]; then
    dry_run=true
  fi

  # Cache ids grow with creation time: the highest id of each task and platform is the one to keep.
  local superseded
  superseded=$(gh cache list --ref refs/heads/main --key "$KEY_PREFIX" --sort created_at \
    --order desc --limit 100 --json id,key,sizeInBytes --jq '
      group_by(.key | sub("(-[0-9a-f]{8,})+$"; ""))
      | map(sort_by(.id) | reverse | .[1:][])
      | .[] | "\(.id) \(.key) \(.sizeInBytes / 1000000 | floor)"')

  if [[ -z $superseded ]]; then
    echo "no superseded cargo caches on main"
    return 0
  fi

  local id key megabytes
  while read -r id key megabytes; do
    if [[ $dry_run == true ]]; then
      echo "would delete $key ($megabytes MB)"
    else
      gh cache delete "$id"
      echo "deleted $key ($megabytes MB)"
    fi
  done <<< "$superseded"
}

main "$@"
