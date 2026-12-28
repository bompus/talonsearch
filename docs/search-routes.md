# Search routes for a website

A search route in your own server lets visitors search, and `authorize` decides which documents each may see. [Ways to connect](ways-to-connect.md) says which frameworks work with which function.

## Hono, Elysia, Bun.serve and Next.js App Router

```ts
import { createTalonHandler } from "talonsearch/handler";
import { TalonHttpClient } from "talonsearch";
import { readSession } from "./session"; // your own

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });

export const searchHandler = createTalonHandler(
  { client, index: "articles" },
  {
    maxLimit: 50,
    async authorize(req) {
      // The tenant comes from a session that you have checked, never from what the caller sends.
      const session = await readSession(req.headers.get("cookie"));
      if (!session) {
        return new Response(JSON.stringify({ ok: false, error: "unauthorized" }), { status: 401 });
      }
      return { tenant_id: session.tenantId, status: "active" };
    },
  },
);
// Hono:    app.all("/api/search", (c) => searchHandler(c.req.raw));
// Elysia:  app.all("/api/search", ({ request }) => searchHandler(request));
// Next.js: export const GET = searchHandler; export const POST = searchHandler;
```

## Express, Fastify and `node:http`

```ts
import http from "node:http";
import { TalonHttpClient } from "talonsearch";
import { createTalonNodeHandler } from "talonsearch/handler";

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
const handler = createTalonNodeHandler(
  { client, index: "articles" },
  { authorize: () => ({ tenant_id: 7 }) },
);

http.createServer((req, res) => void handler(req, res)).listen(3000);
```

## Filters, counts and sorting for visitors

A visitor can filter, count and sort only by those [fields of your own](fields.md#filters-of-your-own) that you name:

```ts
createTalonHandler(
  { client, index: "products" },
  {
    authorize,
    filterFields: ["brand", "price"],
    facetFields: ["brand", "price"],
    sortFields: ["price", "added_at"],
  },
);
```

A field that `authorize` filters by cannot be counted, because a count leaves out the filter on its own field and would show what is hidden.
