# TalonSearch repository guidance

This file adds to your own rules for work on this repository. The checks are
in CONTRIBUTING.md; run `bun run check` before landing.

## Landing

The maintainer lands pull requests; contributors' commits keep their author
(see CONTRIBUTING.md). When you land for the maintainer, open a pull request
for the record, then fast-forward `main` to the branch head with
`git push origin <branch>:main` and delete the branch; a script that runs that
fast-forward push is fine. GitHub's merge buttons and any command that merges
through GitHub (`gh pr merge`, the merge API) are off limits, because they write
the account's profile name into the public history.

Commits you write on `main` carry `bompus <bompus@users.noreply.github.com>`
as author and committer, set per commit with
`git -c user.name=bompus -c user.email=bompus@users.noreply.github.com commit`.
To land an outside contributor's pull request, rebase it onto `main` with that
committer identity and push the result to its branch. If you cannot push
there, close the pull request with a comment naming the landing commit.

## Releases

`CHANGELOG.md` tells users what is different from the last release they could
get. Until the first release it only lists what TalonSearch does, under
`Added`: a new feature gets a line in the same commit, or changes the line it
belongs to, and a fix or a speed-up gets none. A step that people on an
unreleased build must take stands above the list. After that, a change users
will notice since the last release gets an entry under `Unreleased` in the
same commit. Figures of a speed-up belong in its pull request.

Before every version bump, re-run the benchmarks on the code being released
(`bun run bench:quick` or the full isolated benchmark protocol), regenerate the
dual-theme SVG charts (`bun run bench:charts`), verify README figures match
`bench/results/latest.json`, then record the run with
`node bench/check-benchmarked.mjs --record`. Commit the record together with the
change it covers, not on its own. The publish workflow runs the same script
without the flag and stops when the recorded version, source tree hashes, or
README headline numbers differ from what is being tagged.

Then prepare one release commit that moves the `Unreleased` entries into a
dated version section and sets `Cargo.toml`, `packages/talonsearch/package.json`
(including `@talonsearch/*` `optionalDependencies`), and
`packages/python/pyproject.toml` versions to match. Once verified on `main`,
tag `v<version>` (plus `packages/go/v<version>` for the Go submodule).
Publishing, tagging, flipping visibility public, and announcing wait for the
maintainer's go.

## Rust invariants

- Keep `unsafe_code = "deny"` at the workspace level; every justified `unsafe`
  block (`memmap2::Mmap`, C-ABI FFI boundaries, `malloc_trim`) carries
  `#[expect(unsafe_code, reason = "...")]`.
- Do not add `panic = "abort"` or `-C target-cpu=native` to `Cargo.toml`
  release profiles so prebuilt shared libraries stay portable and panic-safe.
- Keep `crates/talonsearch-core` free of HTTP/async runtime bloat; network I/O
  belongs in `talonsearchd`, `talonsearch-pg-cdc`, and `talonsearch-mysql-cdc`.

## Public repository

Write nothing that names a private project, private repository, private host,
local path, home directory, customer data, or credential.
