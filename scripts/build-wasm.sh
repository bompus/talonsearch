#!/usr/bin/env bash
# Builds the browser WebAssembly engines into the TypeScript package:
# - dist/talonsearch.wasm    (all 28 Snowball stemmer languages)
# - dist/talonsearch-en.wasm (English and `none` only; smaller download for English sites)
# Needs `rustup target add wasm32-unknown-unknown`.
set -euo pipefail
cd "$(dirname "$0")/.."

target=wasm32-unknown-unknown
out="${CARGO_TARGET_DIR:-target}/$target/wasm/talonsearch_wasm.wasm"
mkdir -p packages/talonsearch/dist

TALONSEARCH_BUN_ZSTD="" "${CARGO:-cargo}" build --locked --package talonsearch-wasm --target "$target" --profile wasm
cp "$out" packages/talonsearch/dist/talonsearch.wasm

TALONSEARCH_BUN_ZSTD="" "${CARGO:-cargo}" build --locked --package talonsearch-wasm --no-default-features --features memory,bundles --target "$target" --profile wasm
cp "$out" packages/talonsearch/dist/talonsearch-en.wasm
