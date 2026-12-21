# Contributing to TalonSearch

Thanks for helping improve TalonSearch.

## Prerequisites

- Rust toolchain (`rustc`, `cargo`, `rustfmt`, `clippy`)
- Bun `>= 1.4.4` (formatting, TypeScript checks, tests, and package harness)
- Optional shell lint tools for CI parity: `shellcheck`, `shfmt`

## Running all checks

Install JS dev dependencies once and run the unified check gate:

```sh
bun install --frozen-lockfile
bun run check
```

`bun run check` runs:

1. `bun fmt --no-script --check` (TypeScript, JSON, Markdown formatting)
2. `oxlint --deny-warnings .` (type-aware TypeScript lint)
3. `bun --check --tsconfig-override tsconfig.json` (strict TypeScript type check)
4. Shell key check, `shfmt -i 2 -bn -ci -d`, and `shellcheck` on tracked shell scripts
5. `scripts/check-rust.sh` (`cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`)
6. `scripts/ensure-native.mjs` (verifies `target/release` binaries match current `crates/` source stamp before TS tests)
7. `bun test packages/talonsearch/test/ conformance/` (TypeScript client, hybrid sync, and conformance tests)

These run separately:

```sh
bun run test:node    # Node-API ESM test
bun run test:sqlite  # SQLite loadable extension tests
bun run bench:full   # repeatable 200,000-document benchmark
```

## Fast native edit-test builds & profiling

- **Fast local rebuilds:** Run `bun run build:native:quick` (uses `[profile.quick]` with `lto = false`, `codegen-units = 16`, `incremental = true`) for fast edit-and-test loops. Never measure performance with a `quick` build; run `bun run build:native` (`--release`) before benchmarking.
- **CPU profiling without editing `Cargo.toml`:** Keep line tables and symbols via Cargo env overrides:
  ```sh
  CARGO_PROFILE_RELEASE_DEBUG=line-tables-only CARGO_PROFILE_RELEASE_STRIP=none cargo build --release --workspace
  ```
  When inspecting `perf.data`, pass `perf report --stdio --no-children --no-inline -g none --sort dso,sym` to avoid inline-expansion stalls on large binaries. When load-testing `talonsearchd` with `oha`, pass `--latency-correction -q <rate>` to prevent coordinated omission.

## Pull requests

- Keep changes focused on one topic with tests covering new behavior and edge cases.
- Add a user-visible line under `## Unreleased` in `CHANGELOG.md`.
- Never commit private credentials, customer data, or hardcoded home paths.
- Keep `unsafe` blocks minimal and annotated with `#[expect(unsafe_code, reason = "...")]`.

## Releasing

Tagging `vX.Y.Z` on `main` triggers `.github/workflows/publish.yml`, which verifies version parity across `Cargo.toml`, `packages/talonsearch/package.json` (including `@talonsearch/*` optional dependencies), and `packages/python/pyproject.toml`, builds the 5 native targets and Python wheel, publishes to npm via OIDC trusted publishing, and creates the GitHub Release with `SHA256SUMS.txt`.

For the Go submodule (`packages/go/go.mod`), also push the submodule tag `packages/go/vX.Y.Z` pointing to the same commit so `go get github.com/bompus/talonsearch/packages/go@vX.Y.Z` resolves cleanly.
