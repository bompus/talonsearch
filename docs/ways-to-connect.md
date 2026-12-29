# Ways to connect

TalonSearch exposes one consistent typed API across four TypeScript entrypoints (plus zero-dep clients for [Python](../packages/python/README.md), [PHP](../packages/php/README.md), and [Go](../packages/go/README.md), and a [Kotlin package for Android](android.md)):

1. **Universal HTTP / Unix Domain Socket (`talonsearch`, zero native deps):**
   Connects to `talonsearchd` via standard `fetch` (`http://127.0.0.1:7700` or `{ baseUrl: "http://localhost", unix: "/tmp/talonsearch.sock" }` on Bun). Works on Node.js >=22.12, Bun, Deno, Cloudflare Workers, and browsers.
2. **Framework HTTP Handlers (`talonsearch/handler`, zero deps):**
   - `createTalonHandler(backend, opts?)` → standard Web Fetch `(req: Request) => Promise<Response>` for Hono, Elysia, `Bun.serve`, Deno, Workers, Next.js App Router, SvelteKit, Remix / React Router, Astro, and Nitro.
   - `createTalonNodeHandler(backend, opts?)` → Node `(req, res)` wrapper for Express, Fastify, Koa, and `node:http`.
   - Callers can filter on the engine's field names. List your own in `filterFields` to allow them too.
   - Both accept either a `TalonNativeIndex` or `{ client: TalonHttpClient, index: "articles" }` and support an `authorize(req, ctx)` hook that injects/overrides server-side ACL filters (e.g. `{ account_id: 7 }`).
3. **Embedded & Hybrid Live Reader (`talonsearch/native`, Bun + Node.js):**
   Uses a static `"bun"` export condition (`bun:ffi`, zero dynamic `require()` so Bun `--compile --trim` bundles cleanly) on Bun and zero-dependency Node-API (`process.dlopen`) on Node.js. Standard queries (`limit <= 256`, `offset === 0`, no facets/snippets/`include_docs`) run over the zero-JSON binary fast path (`talon_search_filtered`). Use `TalonNativeIndex.openReadOnlyLive("./data/articles")` alongside a single writer (`talonsearchd` or CDC, enforced by `writer.lock`) for atomic `state.shm` live sync with zero sockets.
4. **In the browser itself (`talonsearch/browser`, zero deps):**
   Runs the engine as WebAssembly in a web worker, without a server. `TalonBrowserIndex.openOrCreate("products", { schema })` keeps the documents in the browser for the next visit, and `createEmpty({ schema })` only in memory. See [Search in the browser](browser.md).
