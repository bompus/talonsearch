#!/usr/bin/env bash
# Stress-runs the tests that flake only under CI conditions: the bun-malloc scavenger
# give-back suite (CI's exact nextest invocation and environment, but --retries 0) and
# the completion looks-count test, repeated under a 4-CPU pin when taskset is available.
# Fails on the first failure. Run this before pushing changes that touch the bun-malloc
# scavenger or completion looks counting. It is a local gate only; `bun run check` does
# not run it.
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
  '' | *[!0-9]* | 0)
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

# The scavenger list from .github/workflows/ci.yml, at --retries 0 so a flake fails here
# instead of being masked by a retry.
scavenger='test(/(^|::)(a_minimal_purge_size_does_not_keep_free_memory|what_is_freed_in_a_swept_orphan_is_given_back|what_is_freed_in_the_swept_pages_of_a_sleeping_thread_is_given_back|the_scavenger_does_that_for_a_parked_thread)$/)'

run_scavenger() {
  if command -v cargo-nextest >/dev/null 2>&1; then
    run_pinned env CARGO_PROFILE_DEV_OPT_LEVEL=1 CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="" \
      "$CARGO_BIN" nextest run --locked \
      --manifest-path crates/bun-malloc/Cargo.toml --target-dir target/bun-malloc \
      --test-threads 1 --retries 0 -E "$scavenger"
  else
    echo "cargo-nextest not found, running the scavenger tests with cargo test instead" >&2
    local name
    for name in \
      a_minimal_purge_size_does_not_keep_free_memory \
      what_is_freed_in_a_swept_orphan_is_given_back \
      what_is_freed_in_the_swept_pages_of_a_sleeping_thread_is_given_back \
      the_scavenger_does_that_for_a_parked_thread; do
      run_pinned env CARGO_PROFILE_DEV_OPT_LEVEL=1 CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="" \
        "$CARGO_BIN" test --locked \
        --manifest-path crates/bun-malloc/Cargo.toml --target-dir target/bun-malloc \
        -- --test-threads 1 "$name"
    done
  fi
}

for round in $(seq 1 "$repeats"); do
  echo "round $round/$repeats: bun-malloc scavenger suite"
  run_scavenger
  echo "round $round/$repeats: completion looks test"
  run_pinned env CARGO_PROFILE_DEV_OPT_LEVEL=1 \
    "$CARGO_BIN" test -p talonsearch-core --lib --locked \
    -- query::stop_tests::a_completion_of_very_many_words_has_looks_in_it --exact
done
echo "flaky stress: $repeats rounds passed"
