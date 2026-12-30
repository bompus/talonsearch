# TalonSearch

Zero-dependency TypeScript client and framework handlers for [TalonSearch](https://github.com/bompus/talonsearch):

- **`TalonHttpClient`** (`talonsearch`) — universal `fetch` over HTTP/1.1 or Bun Unix Domain Sockets (`search`, `searchIds`, `searchIndexes`, `msearch`, `complete`, `completeIndexes`, `getDoc`, `getDocs`, `upsert`, `update`, `sync`, `delete`, `stats`, and `index(name)` to bind one index, typed `TalonHttpError`) with zero native dependencies
- **`createTalonHandler` / `createTalonNodeHandler`** (`talonsearch/handler`) — zero-dependency standard Web Fetch handler (Hono, Elysia, `Bun.serve`, Deno, Workers, Next.js, SvelteKit, Remix, Astro, Nitro) and Node.js HTTP wrapper (Express, Fastify, Koa, `node:http`) with server-enforced multi-tenant `authorize` ACL injection
- **`TalonNativeIndex`** (`talonsearch/native`, **Bun + Node.js**) — in-process embedded mode and hybrid zero-IPC `openReadOnlyLive` shared-memory mode (`state.shm`) running over `bun:ffi` on Bun and zero-dependency Node-API (`process.dlopen`) on Node.js (`openOrCreate`, `createEmpty`, `buildAndOpen`, `open`, `openReadOnlyLive`, `search`, `searchIds`, `searchIndexes`, `msearch`, `complete`, `completeIndexes`, `getDoc`, `getDocs`, `upsert`, `update`, `sync`, `delete`, `fromConfig`), auto-resolving precompiled `@bompus/talonsearch-<os>-<arch>` binaries
- **`TalonBrowserIndex`** (`talonsearch/browser`) — the engine as WebAssembly in a web worker of your page, with the documents kept in the browser between visits. See [Search in the browser](https://github.com/bompus/talonsearch/blob/main/docs/browser.md)

## Install

```bash
npm install talonsearch
# or: bun add talonsearch
```

Prebuilt native binaries (`@bompus/talonsearch-<os>-<arch>`) and the browser WebAssembly build are included. See [Install](https://docs.bompus.com/talonsearch/install/) for source builds and platform details.

```ts
import { TalonHttpClient } from "talonsearch";

type Product = { id: number; name: string; price: number };
const client = new TalonHttpClient();
await client.createIndex("products", {
  schema: { fields: { name: "title", price: "number" } },
});
const products = client.index<Product>("products");

await products.upsert(rows); // one, a list, or an (async) iterable
await products.update(1, { price: 9 }); // only the price changes
await products.sync(allRows); // the index now matches exactly
await products.delete([4, 5]);
```

Create the index with [`fields`](https://github.com/bompus/talonsearch/blob/main/docs/fields.md) to say what each field of your documents is.

See the [repository README](https://github.com/bompus/talonsearch#readme), [guide](https://github.com/bompus/talonsearch/blob/main/docs/README.md), and [llms.txt](https://github.com/bompus/talonsearch/blob/main/llms.txt) for full documentation.
