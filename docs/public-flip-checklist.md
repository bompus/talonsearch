# Public Flip Checklist (`bompus/talonsearch`)

This repository starts private during initial rapid development and is intended to switch public as soon as `v0.1.0` stabilizes.

## Pre-flip verification

- [ ] **History & privacy audit:** scan full `git log -p` for any private repository name, private host, home directory path, credential, or non-synthetic data.
- [ ] **Benchmark & README gate:** run isolated benchmark suite on final `v0.1.0` code, regenerate `docs/*-{dark,light}.svg` via `bun run bench:charts`, and verify `node bench/check-benchmarked.mjs` passes with zero README number drift.
- [ ] **CI green on `main`:** Rust (`fmt`, `clippy -D warnings`, `test`) and TypeScript (`bun run check`, `npm pack --dry-run`) all green on GitHub Actions.
- [ ] **Licensing & community files:** `LICENSE` (MIT), `SECURITY.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `THIRD_PARTY_NOTICES.md`, and `CHANGELOG.md` reviewed.
- [ ] **GitHub repository settings:** set description, topics (`search-engine`, `rust`, `full-text-search`, `bm25`, `zstd`, `postgresql`, `cdc`, `bun`, `typescript`), social preview image, and enable private vulnerability reporting.
- [ ] **Flip visibility to Public** on GitHub (`gh repo edit bompus/talonsearch --visibility public --accept-visibility-change-consequences` with explicit owner approval).
- [ ] **Registry setup:** configure npm OIDC trusted publishing for `talonsearch` (and optional `@talonsearch/*` native binary subpackages) + `crates.io` publish for `talonsearch-core`, `talonsearchd`, and `talonsearch-pg-cdc`.
- [ ] **Release `v0.1.0`:** cut release commit, tag `v0.1.0`, verify npm & crates.io availability, and remove this checklist or mark it complete.
