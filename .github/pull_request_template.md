## Summary

- What changed and why:

## Verification

- [ ] `bun run check` passes locally (format, oxlint, typecheck, shell, cargo fmt/clippy/test, conformance)
- [ ] `## Unreleased` in `CHANGELOG.md` is right for users: what is different from the last release, or, before the first one, what TalonSearch does
- [ ] Benchmark figures and charts refreshed if indexing, codec, or query paths changed (`bench/check-benchmarked.mjs`)
- [ ] Confirmed no private paths, credentials, or sample PII appear in diffs or fixtures
