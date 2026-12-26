#!/usr/bin/env bash
# Packs the programs and libraries of a build as a release does.
#   make-archive.sh <folder of the build> <platform> <out>
# <platform> is linux-x64, linux-arm64, darwin-arm64, darwin-x64 or win32-x64. Prints the archive.
# With Bun's zstd in the build, TALONSEARCH_BUN_ZSTD is set, and its license goes along.
set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "usage: make-archive.sh <folder of the build> <platform> <out>" >&2
  exit 2
fi
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
build="$1"
platform="$2"
out="$3"

exe=""
case "$platform" in
  linux-*) libraries=(libtalonsearch_ffi.so libtalonsearch_sqlite.so) ;;
  darwin-*) libraries=(libtalonsearch_ffi.dylib libtalonsearch_sqlite.dylib) ;;
  win32-*)
    libraries=(talonsearch_ffi.dll talonsearch_sqlite.dll)
    exe=".exe"
    ;;
  *)
    echo "unknown platform: $platform" >&2
    exit 2
    ;;
esac

version="$(awk -F '"' '/^version[[:space:]]*=/ { print $2; exit }' "$root/Cargo.toml")"
licenses=(LICENSE LICENSE-bun-malloc LICENSE-third-party.txt)
cp "$root/LICENSE" "$build/LICENSE"
cp "$root/crates/bun-malloc/LICENSE" "$build/LICENSE-bun-malloc"
cp "$root/packages/LICENSE-third-party.txt" "$build/"
if [[ -n "${TALONSEARCH_BUN_ZSTD:-}" ]]; then
  cp "$root/native/bun-zstd/LICENSE" "$build/LICENSE-bun-zstd"
  licenses+=(LICENSE-bun-zstd)
fi
mkdir -p "$out"
archive="$out/talonsearch-v$version-$platform.tar.gz"
tar -czf "$archive" -C "$build" "${licenses[@]}" \
  "talonsearch$exe" "talonsearchd$exe" "talonsearch-pg-cdc$exe" "talonsearch-mysql-cdc$exe" \
  "${libraries[@]}"
echo "$archive"
