#!/usr/bin/env bash
# Builds the browser engines into the TypeScript package, which loads the one that a page needs:
#
#   dist/talonsearch-en.wasm           documents that the page adds; English, or words as they are
#   dist/talonsearch.wasm              the same for every language: the word endings of all 28, and searches
#                                      inside Chinese, Japanese and Korean text
#   dist/talonsearch-bundle-en.wasm    a ready-made `.tsb` file; English, or words as they are
#   dist/talonsearch-bundle.wasm       the same for every language
#
# A page downloads the engine before its first search, so each is built for a small download.
# Needs Bun and `rustup target add wasm32-unknown-unknown`.
set -euo pipefail
cd "$(dirname "$0")/.."

target=wasm32-unknown-unknown
dist=packages/talonsearch/dist
mkdir -p "$dist"
bun install --cwd scripts/wasm-opt --frozen-lockfile --ignore-scripts

# At LLVM's own threshold for `opt-level = "s"`, copies of small functions make the files 3% larger and
# searches no faster.
export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS="-Cllvm-args=-inline-threshold=10"
export TALONSEARCH_BUN_ZSTD=""

build() {
  local name="$1" features="$2"
  # A folder for each, or they would wait for each other.
  local folder="${CARGO_TARGET_DIR:-target}/engines/$name"
  "${CARGO:-cargo}" build --quiet --locked --package talonsearch-wasm --no-default-features \
    --features "$features" --target "$target" --profile wasm --target-dir "$folder"
  # The features of WebAssembly are those that Rust uses on its own. Inlining would make facets slower.
  bun scripts/wasm-opt/node_modules/binaryen/bin/wasm-opt \
    "$folder/$target/wasm/talonsearch_wasm.wasm" -o "$dist/$name.wasm" \
    -O2 --shrink-level 1 --converge --skip-pass=inlining-optimizing \
    --strip-debug --strip-producers --strip-target-features \
    --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int --enable-mutable-globals \
    --enable-multivalue --enable-reference-types
}

# All at once, as the compiler has one thread for most of each.
jobs=()
build talonsearch-en memory &
jobs+=($!)
build talonsearch memory,all-stemmers,cjk &
jobs+=($!)
build talonsearch-bundle-en bundles &
jobs+=($!)
build talonsearch-bundle bundles,all-stemmers,cjk &
jobs+=($!)
failed=0
for job in "${jobs[@]}"; do
  wait "$job" || failed=1
done
exit "$failed"
