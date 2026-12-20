# talonsearch

Zero-dependency TypeScript client for [TalonSearch](https://github.com/bompus/talonsearch) supporting:

- **`TalonHttpClient`** — universal `fetch` over HTTP/1.1 or Bun Unix Domain Sockets (zero native dependencies)
- **`TalonNativeIndex`** (`talonsearch/native`) — in-process `bun:ffi` embedded mode and hybrid zero-IPC `openReadOnlyLive` shared-index mode (`state.shm`)
- **`TalonIpcClient`** — persistent low-latency line-framed TCP / Unix socket IPC
- **`talonsearch/elysia`** — zero-dependency structural route helper for Bun/Elysia apps

See the [repository README](../../README.md) and [guide](../../docs/guide.md) for full usage.
