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
    filterFields: ["category", "published"], // what a visitor may filter by
    facetFields: ["category"], // and see the counts of
    sortFields: ["published"],
    async authorize(req) {
      // The customer comes from a session that you have checked, never from what the caller sends.
      const session = await readSession(req.headers.get("cookie"));
      if (!session) {
        return new Response(JSON.stringify({ ok: false, error: "unauthorized" }), { status: 401 });
      }
      return { account_id: session.accountId, status: "active" };
    },
  },
);
// Hono:    app.all("/api/search", (c) => searchHandler(c.req.raw));
// Elysia:  app.all("/api/search", ({ request }) => searchHandler(request));
// Next.js: export const GET = searchHandler; export const POST = searchHandler;
```

A visitor can search, and nothing else, until you name fields in `filterFields`, `facetFields` and `sortFields`. What `authorize` returns always wins over a visitor's filter. A field that `authorize` filters by is never counted, because its counts would show what the filter hides.

## Express, Fastify and `node:http`

```ts
import http from "node:http";
import { TalonHttpClient } from "talonsearch";
import { createTalonNodeHandler } from "talonsearch/handler";

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
const handler = createTalonNodeHandler(
  { client, index: "articles" },
  { authorize: () => ({ account_id: 7 }) },
);

http.createServer((req, res) => void handler(req, res)).listen(3000);
```

## Filters, counts and sorting for visitors

A visitor can filter, count and sort only by those [fields of your own](fields.md#filtering) that you name:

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

## Marks and explanations

With `highlight: true`, a title or snippet is ready for the HTML of your page: the text is escaped and only `<mark>` is HTML. So that it stays that way, a visitor who sends `highlight_pre`, `highlight_post` or `highlight_escape_html: false` gets `403`. Set `allowHighlightMarkup: true` if your own page sends them, and put the text into the page as text, not as HTML.

`explain` shows how each hit got its score, and `include_docs` returns whole documents. Visitors get them with `allowExplain: true` and `allowIncludeDocs: true`.

## Private text fields

Fields marked `private` or `private html` in the schema are never searched, completed, or returned by default, and visitors cannot pass `include_private` in query strings or POST bodies. To unlock them for privileged roles, return `{ filter: ..., include_private: true }` from `authorize`.

- **After a failed write, open the index again.** Private text is kept in an index of its own beside the public one. When a write fails halfway, for example because the disk is full, only one of them has it. New and changed documents can be in the public one while another program that has the index open still finds the old private words. A deleted document can be gone from the private one while the public one still has it. Opening the index for writing builds the private one again from the public one. Then repeat the write or the delete that failed.
- **A new index folder shares what the folder above shares.** TalonSearch sets only the usual rights of its folders, and Linux, macOS and Windows give a new folder the access list entries that the one above passes on. `getfacl` shows them on Linux, as lines that start with `default:`, `ls -lde` on macOS, and `icacls` on Windows, marked `(OI)` or `(CI)`. Do not put an index with private fields in a folder that lets others read its content this way.
