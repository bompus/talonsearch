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
# Compiles for other systems too, on any system. `true` stands in for the C compiler, as nothing is linked.
# Cross targets cannot link the native Linux zstd library.
check_target() {
  local target="$1" command="$2"
  shift 2
  if [[ -d "$(rustc --print target-libdir --target "$target" 2>/dev/null)" ]]; then
    env TALONSEARCH_BUN_ZSTD= "CC_${target//-/_}=true" "CXX_${target//-/_}=true" "AR_${target//-/_}=true" \
      "$CARGO_BIN" "$command" --locked --target "$target" "$@"
  else
    echo "SKIPPED: the code for $target (\`rustup target add $target\` installs what it needs)" >&2
  fi
}
check_target x86_64-pc-windows-gnu check --workspace --all-targets
check_target aarch64-linux-android clippy -p talonsearch-ffi --lib -- -D warnings
check_target wasm32-unknown-unknown clippy --package talonsearch-wasm --no-deps -- -D warnings
check_target wasm32-unknown-unknown clippy --package talonsearch-wasm --no-default-features --no-deps -- -D warnings
if "$CARGO_BIN" nextest --version >/dev/null 2>&1; then
  "$CARGO_BIN" nextest run --workspace --locked
  "$CARGO_BIN" test --workspace --doc --locked
else
  "$CARGO_BIN" test --workspace --locked
fi
# Elsewhere the servers use the system's allocator.
case "$(uname -m)" in
  x86_64 | amd64 | aarch64 | arm64)
    CARGO_PROFILE_DEV_OPT_LEVEL=1 CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="" \
      "$CARGO_BIN" test --locked --manifest-path crates/bun-malloc/Cargo.toml --target-dir target/bun-malloc
    ;;
esac
bash scripts/check-flaky-stress.sh 1
