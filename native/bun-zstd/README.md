# Bun's zstd for TalonSearch

[Bun](https://github.com/oven-sh/bun/tree/main/src/zstd) has a zstd in Rust and C++ that packs our stored documents faster than the C one. Its source is not in this repository, and it needs a Rust nightly. `build.ts` gets the source, builds a static library with a small C interface, and keeps it in `~/.cache/talonsearch/bun-zstd`. The rest of TalonSearch stays on stable Rust and links that library if `TALONSEARCH_BUN_ZSTD` names its folder. [CONTRIBUTING.md](../../CONTRIBUTING.md#buns-zstd) tells how to use it.

- `BUN_COMMIT` is the one place that names Bun's version. That commit names the nightly and the commit of [Highway](https://github.com/google/highway), whose vector functions the C++ files use.
- `src/lib.rs` is the C interface. `crates/talonsearch-core/src/block_zstd/bun.rs` calls it.
- `build_options.rs` stands in for a file that Bun's own build generates.
- `LICENSE` holds the licenses of Bun, zstd, Highway and the crates that Bun's zstd uses. Whatever contains the library must carry it.

`bun native/bun-zstd/build.ts --update` moves `BUN_COMMIT` and `Cargo.lock` to the newest commit of Bun, or to one that you name, and builds it. If `Cargo.lock` has new crates, add their licenses to `LICENSE`. Then run the Rust tests with it, which compare it with the C zstd, and measure speed and size before landing it.

The library packs at level 9 on the calling thread. In all four size classes this level uses Bun's Lazy strategy, which needs only the brief and linked parsers. When updating Bun, check the level table, the choice of parser in `matches/ladder.rs` and the use of workers in `stream.rs` before changing the checks in `build.ts`.

The build uses the nightly's `rust-src` component to compile a separate standard library with panic unwinding and no backtrace symbolizer. A panic in Bun's code counts as a damaged block when one is read. When one is packed, the C zstd packs the rest of that chunk instead.

The library holds its vector code twice, for processors with AVX2 and for all others. `nm -C <the .a file> | grep -oE 'N_(SSE2|SSSE3|SSE4|AVX2)' | sort | uniq -c` counts the functions of each. A new processor never runs the older copy, so test that one in a debugger: call `hwy::SetSupportedTargetsForTest(0x5000)` before the first use, and see with a breakpoint which one runs.
