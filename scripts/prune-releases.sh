#!/usr/bin/env bash
# Deletes old local releases: keeps the active one, the newest other one, and every pinned one.
# A project pins a release by writing its commit to a file of its own in the pins directory:
#   echo 0123456789ab >~/.local/share/talonsearch/pins/my-project
# Names each project whose pin is not the active release.
# Usage: scripts/prune-releases.sh <share_dir> <active_release_name>
set -euo pipefail

share_dir="${1:?usage: prune-releases.sh <share_dir> <active_release_name>}"
active="${2:?usage: prune-releases.sh <share_dir> <active_release_name>}"
releases_dir="$share_dir/releases"
pins_dir="$share_dir/pins"

pins=()
shopt -s dotglob # a pin file may have a hidden name
for pin_file in "$pins_dir"/*; do
  [[ -f "$pin_file" ]] || continue
  # An unreadable or malformed pin stops the run, because guessing could delete a release in use.
  content="$(<"$pin_file")"
  read -r -d '' -a words <<<"$content" || true
  if [[ "${#words[@]}" -eq 0 ]]; then
    echo "pin file is empty, so nothing was pruned: $pin_file" >&2
    exit 1
  fi
  for sha in "${words[@]}"; do
    if [[ ! "$sha" =~ ^[0-9a-f]{7,40}(-dirty)?$ ]]; then
      echo "not a commit in pin file, so nothing was pruned: $pin_file: $sha" >&2
      exit 1
    fi
    # Releases carry 12 characters, with `-dirty` after them for a build of uncommitted changes.
    sha="${sha%-dirty}"
    pins+=("${sha:0:12}")
    found=0
    for rel in "$releases_dir/${pins[-1]}"*; do
      [[ -d "$rel" ]] && found=1
    done
    if [[ "$found" -eq 0 ]]; then
      echo "warning: ${pin_file##*/} pins $sha, which is not installed" >&2
    elif [[ "$active" != "${pins[-1]}"* ]]; then
      echo "note: ${pin_file##*/} still uses ${pins[-1]}, not the new $active; tell its owner" >&2
    fi
  done
done

is_pinned() {
  local name="$1" pin
  for pin in ${pins[@]+"${pins[@]}"}; do
    [[ "$name" == "$pin"* ]] && return 0
  done
  return 1
}

kept=0
while IFS= read -r base; do
  [[ -n "$base" && "$base" != .* && "$base" != "$active" ]] || continue
  is_pinned "$base" && continue
  kept=$((kept + 1))
  if [[ "$kept" -gt 1 ]]; then
    rm -rf "${releases_dir:?}/$base"
  fi
done < <(find "$releases_dir" -mindepth 1 -maxdepth 1 -type d -printf '%T@ %f\n' | sort -rn | cut -d ' ' -f 2-)
