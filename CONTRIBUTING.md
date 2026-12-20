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
6. `bun test packages/talonsearch/test/ conformance/` (TypeScript client, hybrid sync, and conformance tests)

## Pull requests

- Keep changes focused on one topic with tests covering new behavior and edge cases.
- Add a user-visible line under `## Unreleased` in `CHANGELOG.md`.
- Never commit private credentials, customer data, or hardcoded home paths.
- Keep `unsafe` blocks minimal and annotated with `#[expect(unsafe_code, reason = "...")]`.
