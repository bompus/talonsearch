#!/usr/bin/env bash
set -euo pipefail

# A temporary folder of its own for all that the tests leave.
if [[ "${TMPDIR:-}" != */talon_check_* ]]; then
  exec bun "$(dirname "$0")/own-temp.ts" bash "$0" "$@"
fi

# Clear git hook env vars so cargo tests running temp repos never target the outer repo.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR

CARGO_BIN="${CARGO_BIN:-}"
if [[ -z "$CARGO_BIN" ]]; then
  if command -v cargo >/dev/null 2>&1; then
    CARGO_BIN="$(command -v cargo)"
  elif [[ -x "$HOME/.cargo/bin/cargo" ]]; then
    CARGO_BIN="$HOME/.cargo/bin/cargo"
  else
    echo "cargo not found on PATH or at \$HOME/.cargo/bin/cargo" >&2
    exit 1
  fi
fi

# `rustc` may be next to cargo only.
PATH="$(dirname "$CARGO_BIN"):$PATH"

# Not `--all`, which would also check the format of crates/bun-malloc. Those files are Bun's.
"$CARGO_BIN" fmt -- --check
"$CARGO_BIN" clippy --workspace --all-targets --locked -- -D warnings
# Compiles for Windows too, on any system. `true` stands in for the C compiler, as nothing is linked.
windows=x86_64-pc-windows-gnu
if [[ -d "$(rustc --print target-libdir --target "$windows" 2>/dev/null)" ]]; then
  env "CC_${windows//-/_}=true" "CXX_${windows//-/_}=true" "AR_${windows//-/_}=true" \
    "$CARGO_BIN" check --workspace --all-targets --locked --target "$windows"
else
  echo "SKIPPED: the code for Windows (\`rustup target add $windows\` installs what it needs)" >&2
fi
# The engine in the browser, for the examples in docs/live. It is empty on any other target.
wasm=wasm32-unknown-unknown
if [[ -d "$(rustc --print target-libdir --target "$wasm" 2>/dev/null)" ]]; then
  env "CC_${wasm//-/_}=true" "AR_${wasm//-/_}=true" \
    "$CARGO_BIN" clippy --package talonsearch-wasm --no-deps --locked --target "$wasm" -- -D warnings
else
  echo "SKIPPED: the code for the browser (\`rustup target add $wasm\` installs what it needs)" >&2
fi
"$CARGO_BIN" test --workspace --locked
# Elsewhere the servers use the system's allocator.
case "$(uname -m)" in
  x86_64 | amd64 | aarch64 | arm64)
    "$CARGO_BIN" test --locked --manifest-path crates/bun-malloc/Cargo.toml --target-dir target/bun-malloc
    ;;
esac
