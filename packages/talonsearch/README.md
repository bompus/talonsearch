# talonsearch

Zero-dependency TypeScript client and framework handlers for [TalonSearch](https://github.com/bompus/talonsearch):

- **`TalonHttpClient`** (`talonsearch`) — universal `fetch` over HTTP/1.1 or Bun Unix Domain Sockets (works on Node >=22.12, Bun, Deno, Cloudflare Workers, and browsers with zero native dependencies)
- **`createTalonHandler` / `createTalonNodeHandler`** (`talonsearch/handler`) — zero-dependency standard Web Fetch handler (Hono, Elysia, `Bun.serve`, Deno, Workers, Next.js, SvelteKit, Remix, Astro, Nitro) and Node.js HTTP wrapper (Express, Fastify, Koa, `node:http`) with server-enforced multi-tenant `authorize` ACL injection
- **`TalonNativeIndex`** (`talonsearch/native`, **Bun only**) — in-process `bun:ffi` embedded mode and hybrid zero-IPC `openReadOnlyLive` shared-memory mode (`state.shm`) using the zero-JSON binary fast path, auto-resolving precompiled `@talonsearch/<os>-<arch>` binaries

See the [repository README](https://github.com/bompus/talonsearch#readme) and [guide](https://github.com/bompus/talonsearch/blob/main/docs/guide.md) for full documentation.
