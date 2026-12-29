#!/usr/bin/env bash
# Builds the engine for browsers into the TypeScript package, as dist/talonsearch.wasm.
# It needs clang and `rustup target add wasm32-unknown-unknown`.
set -euo pipefail
cd "$(dirname "$0")/.."

target=wasm32-unknown-unknown
TALONSEARCH_BUN_ZSTD="" "${CARGO:-cargo}" build --locked --package talonsearch-wasm --target "$target" --profile wasm
mkdir -p packages/talonsearch/dist
cp "${CARGO_TARGET_DIR:-target}/$target/wasm/talonsearch_wasm.wasm" packages/talonsearch/dist/talonsearch.wasm
