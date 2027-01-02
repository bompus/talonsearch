# TalonSearch repository guidance

This file adds to your own rules for work on this repository. The checks are
in CONTRIBUTING.md; run `bun run check` before landing.

## Landing

The maintainer lands pull requests; contributors' commits keep their author (see CONTRIBUTING.md).

When you land for the maintainer, open a pull request for the record. Once its checks pass and the review of its exact
head is clean, fast-forward `main` to that head and delete the branch, with the maintainer's landing script where there
is one. When that script refuses, fix the cause; do not push around it.

GitHub's merge buttons and any command that merges through GitHub (`gh pr merge`, the merge API) are off limits, because
they write the account's profile name into the public history.

Commits you write on the maintainer's behalf, on any branch, carry `bompus <bompus@users.noreply.github.com>` as author
and committer, because the push keeps them as they are. Set it per commit with
`git -c user.name=bompus -c user.email=bompus@users.noreply.github.com commit`. To land an outside contributor's pull
request, rebase it onto `main` with that committer identity and push the result to its branch. If you cannot push there,
close the pull request with a comment naming the landing commit.

## Releases

`CHANGELOG.md` says what is different for users since the last release. A change they will notice gets an entry under
`Unreleased` in the same commit, or changes the entry it belongs to. Before the first release, the changelog only lists
what the project does, under `### Added`, and a fix or a speed-up gets no entry.

Figures of a speed-up belong in its pull request.

Prepare the release commit first (moving `Unreleased` entries into a dated
version section and setting `Cargo.toml`, `packages/talonsearch/package.json`
including `@bompus/talonsearch-*` `optionalDependencies`, and
`packages/python/pyproject.toml` versions to match). On that clean local release
commit, run `bun run build:native` first (so the native library carries the
clean commit SHA), then re-run the benchmarks (`bun run bench:quick` or the full
isolated benchmark protocol), regenerate the dual-theme SVG charts
(`bun run bench:charts`), verify README figures match `bench/results/latest.json`,
and record `bun bench/check-benchmarked.mjs --record`.

After the first release, also record `bench/results/last-release.json` on that
same local release commit: run `bun bench/count.ts <previous-lib> --record`
(instructions and peak memory against the previous release's native library) and
`bun bench/growth.ts --record` (30k vs 300k scaling within the current build),
adding any accepted regressions under `accepted` using metric-qualified keys
(`"instructions:<row>"`, `"memory:<row>"`, or `"growth:<row>"`).

Then measure everything against the last release on a quiet machine:
`bun bench/release-metrics.ts <checkout of the last release> --previous v<previous> --record`
times what users do, and measures memory, download sizes and builds, into
`bench/results/release-metrics.json`. Show the maintainer these times, not
only instruction counts, and every row that got worse: each one is fixed, or
the maintainer accepts it. A new feature gets rows in that script.

Amend the release commit with the updated charts and benchmark records (changes
under `bench/` leave `HEAD:crates`, `HEAD:native`, and `HEAD:packages` intact),
then verify `bun bench/check-benchmarked.mjs` and
`bun scripts/check-last-release.ts v<version>` against the final commit. On the
first release (when no earlier `v*` tag exists), `check-last-release.ts` passes
and says so. Once verified on `main`, tag `v<version>` (plus
`packages/go/v<version>` for the Go submodule). Publishing, tagging and
announcing wait for the maintainer's go. So does making the repository public.

## Rust invariants

- Keep `unsafe_code = "deny"` at the workspace level; every justified `unsafe`
  block (`memmap2::Mmap`, C-ABI FFI boundaries, the memory of zstd) carries
  `#[expect(unsafe_code, reason = "...")]`.
- Do not add `panic = "abort"` or `-C target-cpu=native` to `Cargo.toml`
  release profiles so prebuilt shared libraries stay portable and panic-safe.
- Keep `crates/talonsearch-core` free of HTTP/async runtime bloat; network I/O
  belongs in `talonsearchd`, `talonsearch-pg-cdc`, and `talonsearch-mysql-cdc`.
- On Linux x86_64, build release binaries with `bun run build:native` (or
  `bun scripts/ensure-native.mjs --release --ffi` for `talonsearch-ffi` alone)
  rather than bare `cargo build --release` so Bun's zstd is built and linked
  consistently; set `TALONSEARCH_BUN_ZSTD=` only when explicitly requesting C zstd.

## Public repository

Write nothing that names a private project, private repository, local path, home directory, customer data or credential. The same goes for private hosts.
