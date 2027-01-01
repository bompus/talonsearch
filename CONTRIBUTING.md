# Contributing to TalonSearch

Thanks for helping improve TalonSearch.

## Setup

- Rust toolchain (`rustc`, `cargo`, `rustfmt`, `clippy`)
- Bun `>= 1.4.4` (formatting, TypeScript checks, tests, and package harness)
- `shellcheck` and `shfmt` for the shell checks
- Optional, to find code that does not compile on Windows: `rustup target add x86_64-pc-windows-gnu`
- Optional, for the browser examples: `rustup target add wasm32-unknown-unknown`
- Optional, for the [Android package](#the-android-package): `rustup target add aarch64-linux-android x86_64-linux-android`, the Android SDK with its NDK, and Java 17
- Optional, for [Bun's zstd](#buns-zstd) on Linux x86-64: `git`, `clang++`, binutils and `rustup`
- PHP with FFI and curl, Python 3, Go and Node.js for the client tests. A missing language or PHP extension skips its tests locally and fails the check with `CI=true`.
- Optional, for the database tests: PostgreSQL 17 or later

### Running all checks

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
5. `scripts/check-rust.sh` (`cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, workspace tests via `cargo nextest` plus doctests when installed or `cargo test --locked` otherwise, plus `cargo check` for Windows and Clippy for Android and the browser when their respective targets are installed)
6. `scripts/third-party-licenses.ts --check` (the licenses of the crates match `Cargo.lock`)
7. `scripts/ensure-native.mjs --prefer-quick` (reuses matching release or quick binaries in `target/release` without downgrading a release build; builds quick binaries only when missing or stale. Set `TALONSEARCH_NATIVE_PROFILE=release` to require release binaries, or run `bun run build:native` before benchmarking.)
8. `bench/check-benchmarked.mjs --docs` (figures in the README and docs match the recorded benchmark)
9. `bench/render-charts.ts --check` (charts match it too)
10. `scripts/check-clients-and-tests.ts` (builds `packages/talonsearch/dist` once, then runs `scripts/check-clients.sh --no-build-pkg` for the PHP, Python and Go clients, SQLite extension, Node-API package, browser/benchmark type checks, and `docs/live` tests in parallel with `bun test --timeout 30000 --parallel packages/talonsearch/test/ conformance/`)

The Rust, client and TypeScript tests and `bench:count` each run with a temporary folder of their own, `talon_check_<process number>_…`, which is removed when they end, fail or are stopped (`scripts/own-temp.ts`). So a test need not remove its files. After `kill -9`, and after Ctrl+C in `bun test`, the next run removes the folder and, on Linux, ends the programs that were left. The folder lies where `TMPDIR` says, otherwise in `/var/tmp`.

These run separately:

```sh
bash scripts/check-clients.sh  # only the client tests, after bun run build:native
bun run bench:growth           # check search time as one segment grows, after bun run build:native
bun run test:browsers          # talonsearch/browser in Chromium, Firefox and WebKit
bun run bench:full             # repeatable 200,000-document benchmark
bun run bench:count <library>  # instructions and memory of usual work, against an older library (Linux)
bash scripts/check-flaky-stress.sh  # repeat timing-sensitive tests (10 rounds by default)
```

Run `bun run check` before pushing. It includes one extra round of completion, freeze, heartbeat and live index discovery tests, pinned to four CPUs when available. On Linux x86_64 and arm64 it also runs CI's allocator scavenger tests serially without retries. When changing these paths, run `bash scripts/check-flaky-stress.sh` for more rounds. Windows file sharing and macOS scheduling still need native runners.

`bun run test:browsers` needs clang, `rustup target add wasm32-unknown-unknown`, and once `bun node_modules/playwright-core/cli.js install chromium firefox webkit`. `BROWSERS=firefox` in the environment runs one of them. `bun bench/browser/run.ts` times the package against other engines for the browser.

`bench:growth` compares 30,000 and 300,000 documents on a quiet machine, first on a fresh index and then after updating 1% of the documents without merging away their old versions. It fails when a word, an exclusion, a phrase on the first page or a year filter takes more than twice as long in at least two of three runs. A year filter with an exact total has the same limit on a fresh index. After updates it may take up to five times as long because it also checks which matches are still live. The other rows show how much work still grows with the index.

A feature costs a search that does not use it next to nothing. `bench:count` shows such a cost within seconds, on a busy machine too. Run it for every pull request that changes the engine, also inside a stack, with the `libtalonsearch_ffi.so` of a release build of `main`. It fails when a row grew by more than 0.5%. It also compares the most memory of imports, a merge and searches, and fails when one grew by more than 5% and 4 MiB. It does not replace a measurement of time.

## Fast native edit-test builds & profiling

- **Fast local rebuilds:** Run `bun run build:native:quick` (uses `[profile.quick]` with `lto = false`, `codegen-units = 16`, `incremental = true`) for fast edit-and-test loops. Never measure performance with a `quick` build; run `bun run build:native` (`--release`) before benchmarking.
- **CPU profiling without editing `Cargo.toml`:** Keep line tables and symbols via Cargo env overrides:
  ```sh
  CARGO_PROFILE_RELEASE_DEBUG=line-tables-only CARGO_PROFILE_RELEASE_STRIP=none cargo build --release --workspace
  ```
  When inspecting `perf.data`, pass `perf report --stdio --no-children --no-inline -g none --sort dso,sym` to avoid inline-expansion stalls on large binaries. When load-testing `talonsearchd` with `oha`, pass `--latency-correction -q <rate>` to prevent coordinated omission.

## Bun's zstd

Stored documents are packed with the C zstd, or on Linux x86-64 with that of Bun, which is faster. Both read and write the same files. You need Bun's only to work on it or to measure speed.

- `cargo build` and `cargo test` automatically link the cached Bun zstd on Linux x86-64 once it has been built (and fall back to C when it is not cached); set `TALONSEARCH_BUN_ZSTD=` to force C.
- `bun run build:native` (or `bun scripts/ensure-native.mjs --release --ffi` for `talonsearch-ffi` alone), `bun run check` (for the client tests) and `scripts/install-local.sh` use Bun's if they can build it, and say what is missing if they cannot. The first build downloads its source and takes about a minute; after that it comes from `~/.cache/talonsearch/bun-zstd`.
- `bun native/bun-zstd/build.ts` builds it, installs the Rust nightly and its `rust-src` component with `rustup`, and prints the folder of the library.
- `TALONSEARCH_BUN_ZSTD` decides for all of them: that folder, or an empty value for C. With a folder that does not work, the build fails.

The Rust tests with each:

```sh
cargo test --workspace --locked
TALONSEARCH_BUN_ZSTD="$(bun native/bun-zstd/build.ts)" cargo test --workspace --locked
```

`"zstd"` in `talon_build_info()` (`TalonNativeIndex.buildInfo()` in TypeScript) and in `talonsearch_build_info` of `GET /metrics` says which one a build has. [native/bun-zstd/README.md](native/bun-zstd/README.md) tells how to update it.

## Pull requests

- Keep a change to one topic. A bug fix has a test that fails before the fix.
- A change that users will notice since the last release gets a line under `Unreleased` in [CHANGELOG.md](CHANGELOG.md),
  or changes the line it belongs to. Before the first release, only a new feature does.
- Never commit credentials, customer data, or the names or paths of private projects.
- New behavior and edge cases have tests.
- Keep `unsafe` blocks minimal and annotated with `#[expect(unsafe_code, reason = "...")]`.

Contributions are licensed under the MIT license in `LICENSE`.

## How changes land

The maintainer lands pull requests, and your commits keep you as their author.

## The Android package

`bun run check` compiles the Rust side of `packages/android` when its Rust target is installed. The rest needs the Android SDK, so run it yourself when you change that package, `crates/talonsearch-ffi`, or how files are written:

```sh
export ANDROID_HOME=~/Android/Sdk
bash scripts/build-android.sh
packages/android/gradlew -p packages/android connectedAndroidTest
```

The tests run in an app on every phone and emulator that is connected. One of them ends a process 20 times while it writes. Use an emulator with pages of 16 KB too, such as the system image `system-images;android-36;google_apis_ps16k;x86_64`.

`packages/android/gradle/wrapper` is made by Gradle, and `gradle-wrapper.properties` has the checksum of the Gradle that it downloads.

## Releasing

Tagging `vX.Y.Z` on `main` triggers `.github/workflows/publish.yml`, which verifies version parity across `Cargo.toml`, `packages/talonsearch/package.json` (including `@bompus/talonsearch-*` optional dependencies), and `packages/python/pyproject.toml`, builds the 5 native targets and the Python wheels, publishes to npm and PyPI via OIDC trusted publishing, pushes the server's image to `ghcr.io`, and creates the GitHub Release with `SHA256SUMS.txt` and the changelog section of the version.

The jobs that can publish install no packages. They run `scripts/take-built.ts`, which makes each package folder from the tagged commit and takes only named files from the build jobs. Keep it that way: a dependency that runs in those jobs could publish under our name.

No development dependency makes code that a release ships. `scripts/build-js.ts` turns `packages/talonsearch/src` into JavaScript with Node alone, in the job that publishes it; the tests compare its output with that of `tsc`, which makes only the `.d.ts` files. The job `build-wheels` builds the Python wheels with the one `setuptools` in `.github/wheel-requirements.txt`, checked by hash. To update it, change the version and the hash there together, from the file list on PyPI.

A Python wheel has the native library in it: one wheel for each platform, and one without the library for the others (`scripts/build-wheels.sh`). `docker/Dockerfile` makes the image from the Linux archives of the release (`scripts/make-archive.sh`), so nothing is compiled twice. A job that publishes takes a file only with the digest that the job which built it gave as an output. Packagist reads the PHP package from the version tag, and reads `composer.json` only from the root of a repository, so it is there and not in `packages/php`.

Every package with a program or library in it also has `packages/LICENSE-third-party.txt`, the licenses of the Rust crates inside. `bun run check` fails when it does not match `Cargo.lock`; `bun scripts/third-party-licenses.ts` makes it again.

A program of the release runs on Linux with glibc 2.34 or later, and the workflow stops when a build needs a newer one. The names of the wheels say the same.

For the Go submodule (`packages/go/go.mod`), also push the submodule tag `packages/go/vX.Y.Z` pointing to the same commit so `go get github.com/bompus/talonsearch/packages/go@vX.Y.Z` resolves cleanly.

## Conduct

Participation is covered by the [Code of Conduct](CODE_OF_CONDUCT.md).
