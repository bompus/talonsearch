# talonsearch

Zero-dependency TypeScript client for [TalonSearch](https://github.com/bompus/talonsearch):

- **`TalonHttpClient`** (`talonsearch`) — universal `fetch` over HTTP/1.1 or Bun Unix Domain Sockets (works on Node >=22.12, Bun, Deno, and browsers with zero native dependencies)
- **`TalonNativeIndex`** (`talonsearch/native`) — in-process `bun:ffi` embedded mode and hybrid zero-IPC `openReadOnlyLive` shared-memory mode (`state.shm`) using the zero-JSON binary fast path, auto-resolving precompiled `@talonsearch/<os>-<arch>` binaries

See the [repository README](../../README.md) and [guide](../../docs/guide.md) for full usage.
