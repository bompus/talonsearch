# Bun's memory allocator

The servers, the sync programs and, on Linux, the library use the allocator of [Bun](https://github.com/oven-sh/bun/tree/main/src/malloc), because it gives freed memory back soon after a bulk load. The files here are Bun's, from the commit in `UPSTREAM`, with `stable.patch` applied. It replaces two nightly-only thread locals, so that stable Rust builds them, and clears freed memory without reading it first, because Rust does not let a program read bytes that may never have been written. The script below also takes the C names away, such as `mi_malloc`, except the one that the tests link to, so that the library does not mix with a mimalloc in the program that loads it. Do not edit them by hand.

- `bun scripts/update-bun-malloc.ts` brings in the newest version. Then run `bun run check`, which includes the tests here, and compare speed and memory before landing it.
- `bun scripts/update-bun-malloc.ts --check` tells whether the files are still Bun's with these changes.

Bun's own notes on the design are in [its README](https://github.com/oven-sh/bun/blob/main/src/malloc/README.md). It takes the settings of mimalloc as environment variables, such as `MIMALLOC_ALLOW_THP` and `MIMALLOC_PURGE_DELAY`. The library keeps freed memory for 100 ms, as Bun does, and the servers for 1,000, unless `MIMALLOC_PURGE_DELAY` is set.
