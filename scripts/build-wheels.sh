#!/usr/bin/env bash
# Makes the Python wheels of a release: one with the library in it for each platform, and one
# without it, which pip takes everywhere else and which can only talk to a server.
#   build-wheels.sh <python> <built> <out>
# <python> has the setuptools of .github/wheel-requirements.txt, and nothing is downloaded.
# <built> has a folder npm-<platform> with the library of each platform; one that is missing is
# left out. scripts/take-built.ts has the names that a release needs.
set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "usage: build-wheels.sh <python> <built> <out>" >&2
  exit 2
fi
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
python="$1"
built="$2"
mkdir -p "$3"
out="$(cd -- "$3" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# <platform tag, or any> [library] [license]...
wheel() {
  local tag="$1" args=()
  shift
  rm -rf "$work/python"
  mkdir -p "$work/python"
  cp -R "$root"/packages/python/{pyproject.toml,README.md,LICENSE,src} "$work/python/"
  rm -rf "$work"/python/src/*.egg-info
  if [[ "$tag" != any ]]; then
    cp "$1" "$work/python/src/talonsearch/"
    shift
    args=("--config-settings=--build-option=--plat-name=$tag")
  fi
  local name
  for name in "$@"; do
    cp "$root/$name/LICENSE" "$work/python/LICENSE-$(basename "$name")"
  done
  "$python" -m pip wheel --quiet --no-index --no-deps --no-build-isolation "${args[@]}" \
    -w "$out" "$work/python"
}

wheel any
while read -r platform library tag licenses; do
  if [[ -f "$built/npm-$platform/$library" ]]; then
    read -ra names <<<"$licenses"
    wheel "$tag" "$built/npm-$platform/$library" "${names[@]}"
  fi
done <<'EOF'
linux-x64 libtalonsearch_ffi.so manylinux_2_34_x86_64 crates/bun-malloc native/bun-zstd
linux-arm64 libtalonsearch_ffi.so manylinux_2_34_aarch64 crates/bun-malloc
darwin-arm64 libtalonsearch_ffi.dylib macosx_11_0_arm64
darwin-x64 libtalonsearch_ffi.dylib macosx_10_12_x86_64
win32-x64 talonsearch_ffi.dll win_amd64
EOF
