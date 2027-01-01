#!/usr/bin/env bash
# Repeat timing-sensitive tests under a 4-CPU pin when available. The regular
# check runs one round. Use more rounds when changing the affected code.
# Usage: bash scripts/check-flaky-stress.sh [repeats]  (default 10)
set -euo pipefail
# A temporary folder of its own for all that the tests leave.
if [[ "${TMPDIR:-}" != */talon_check_* ]]; then
  exec bun "$(dirname "$0")/own-temp.ts" bash "$0" "$@"
fi
cd "$(dirname "$0")/.."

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

repeats="${1:-10}"
case "$repeats" in
  '' | *[!0-9]* | 0*)
    echo "repeats must be a positive integer, got: $repeats" >&2
    exit 2
    ;;
esac

# CI runners have 4 CPUs; pinning reproduces their scheduling pressure. Unpinned when
# CPUs 0-3 are not all available to this process (probe first: a cpuset-restricted or
# smaller host fails the pin, and the gate must still run).
pin=()
if command -v taskset >/dev/null 2>&1 && taskset -c 0-3 true >/dev/null 2>&1; then
  pin=(taskset -c 0-3)
else
  echo "SKIPPED: cannot pin to CPUs 0-3, running unpinned" >&2
fi

# Bash 3.2 (macOS) treats expanding an empty array under `set -u` as unbound, so the pin
# goes through this wrapper instead of `"${pin[@]}"` at every call site.
run_pinned() {
  if ((${#pin[@]})); then
    "${pin[@]}" "$@"
  else
    "$@"
  fi
}

# Use the same runner and build targets as the full check so the extra round
# can reuse its binaries. A combined nextest filter can hide a renamed test.
run_exact() {
  local output name
  local -a args=()
  while [[ "$1" != -- ]]; do
    args+=("$1")
    shift
  done
  shift
  if command -v cargo-nextest >/dev/null 2>&1; then
    for name in "$@"; do
      run_pinned "$CARGO_BIN" nextest run --locked "${args[@]}" \
        --test-threads 1 --retries 0 --no-tests fail -- --exact "$name"
    done
    return
  fi

  # libtest exits successfully even when a renamed test no longer matches.
  if ! output=$(run_pinned "$CARGO_BIN" test --locked "${args[@]}" -- --exact --format pretty --color never "$@"); then
    printf '%s\n' "$output" >&2
    return 1
  fi
  for name in "$@"; do
    if [[ "$output" != *"test $name ... ok"* ]]; then
      echo "Expected a passing test named $name" >&2
      return 1
    fi
  done
}

run_scavenger() (
  export CARGO_PROFILE_DEV_OPT_LEVEL=1 CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS=""
  RUST_TEST_THREADS=1 run_exact --manifest-path crates/bun-malloc/Cargo.toml --target-dir target/bun-malloc -- \
    a_minimal_purge_size_does_not_keep_free_memory \
    what_is_freed_in_a_swept_orphan_is_given_back \
    what_is_freed_in_the_swept_pages_of_a_sleeping_thread_is_given_back \
    system::the_scavenger_does_that_for_a_parked_thread
)

for round in $(seq 1 "$repeats"); do
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64 | Linux-amd64 | Linux-aarch64 | Linux-arm64)
      echo "round $round/$repeats: bun-malloc scavenger suite"
      run_scavenger
      ;;
    *) echo "SKIPPED: scavenger probes require Linux on x86_64 or arm64" >&2 ;;
  esac
  echo "round $round/$repeats: completion, freeze, heartbeat and live discovery"
  run_exact --workspace -- \
    query::stop_tests::a_completion_of_very_many_words_has_looks_in_it \
    freeze::tests::a_copy_under_writes_is_one_moment \
    freeze::tests::private_freeze_retries_under_live_writes_and_in_place_updates \
    wire::tests::peer_liveness_accepts_server_heartbeats_and_times_out_silent_peer \
    tests::read_only_live_discovers_outdated_index_after_in_place_upgrade
done
echo "flaky stress: passed $repeats/$repeats"
