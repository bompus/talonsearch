# Third-party notices

- `CODE_OF_CONDUCT.md` is adapted from the [Contributor Covenant](https://www.contributor-covenant.org/), version 2.1, licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
- Rust dependencies are declared in `Cargo.toml` and pinned in `Cargo.lock`. [packages/LICENSE-third-party.txt](packages/LICENSE-third-party.txt) has the licenses of all that are in a released program or library, and goes along with each.
- `crates/talonsearch-core/src/html_names.txt`, the names of signs such as `&amp;`, is made from the [HTML standard](https://html.spec.whatwg.org/entities.json) of the WHATWG, under the BSD 3-Clause license that it has inside source code.
- `crates/bun-malloc` holds the memory allocator of [Bun](https://github.com/oven-sh/bun), with a small patch, under the [MIT license](crates/bun-malloc/LICENSE).
- The release builds for Linux x86-64 contain the zstd of [Bun](https://github.com/oven-sh/bun) (MIT), which is derived from [zstd](https://github.com/facebook/zstd) (BSD), and [Highway](https://github.com/google/highway) (BSD-3-Clause). `native/bun-zstd` builds them from their own repositories and holds [the licenses](native/bun-zstd/LICENSE).
- The tables of accents in `crates/talonsearch-core/src/fold` are made from the [Unicode Character Database](https://www.unicode.org/ucd/), under the [Unicode License v3](crates/talonsearch-core/src/fold/LICENSE-UNICODE).
- The TypeScript runtime package `packages/talonsearch` has **zero** runtime dependencies.
