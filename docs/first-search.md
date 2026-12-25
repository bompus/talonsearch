# Make a first search

Put three products in an index, search them from the command line, then over HTTP and from your own code. This page starts where the [install steps](../README.md#quick-start) end. If you built from source, the `talonsearch` command is `target/release/talonsearch`.

Work in a new, empty folder.

## 1. Describe the index

Save this as `talonsearch.json`:

```json talonsearch.json
{
  "indexes": {
    "products": {
      "fields": { "title": "name", "body": "description", "category": "kind" },
      "stored": ["price"]
    }
  }
}
```

It makes one index, `products`. `name` and `description` are searched, and a match in `name` counts more. You can filter on `kind`. `price` is only kept, to show with the results.

## 2. Load some documents

Save this as `products.jsonl`, one document on each line:

```jsonl products.jsonl
{"id": 1, "name": "Enamel mug", "description": "Light and hard to break, for camping", "kind": "kitchen", "price": 12.5}
{"id": 2, "name": "Camping stove", "description": "Boils a mug of water in three minutes", "kind": "outdoor", "price": 49}
{"id": 3, "name": "Wool blanket", "description": "Warm, for cold nights in a tent", "kind": "outdoor", "price": 65}
```

```bash
talonsearch import products products.jsonl
```

It answers `"written": 3`. The index is now in the folder `talonsearch-data`.

## 3. Search

```bash
talonsearch search products mugs
```

Two products come back, best first, each with its document and a score:

1. "Enamel mug", because the word is in its name. "mugs" finds "mug" too.
2. "Camping stove", which has "mug" in its description.

`"total_hits": 2` is how many were found.

## 4. Filter

```bash
echo '{"q": "mugs", "filter": {"kind": "outdoor"}, "include_docs": true}' | talonsearch search products --request -
```

Now only "Camping stove" is left. `include_docs` asks for the documents. Without it, a whole search written as JSON returns only IDs and scores.

## 5. Search over HTTP

Start the server. It keeps running, so use a second terminal for the next step:

```bash
talonsearch serve
```

It prints `READY` when it can answer. Then ask it:

```bash
curl "http://127.0.0.1:7700/indexes/products/search?q=mugs&kind=outdoor&include_docs=true"
```

You get the same product as in step 4. The server has no login and answers only on this machine. Before other people can reach it, read [Search routes for a website](search-routes.md).

## 6. Use it from your code

This is TypeScript. [Python](../packages/python/README.md), [PHP](../packages/php/README.md) and [Go](../packages/go/README.md) have the same calls:

```ts
import { TalonHttpClient } from "talonsearch";

type Product = { id: number; name: string; description: string; kind: string; price: number };

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
const products = client.index<Product>("products");

await products.upsert([
  { id: 4, name: "Steel mug", description: "Keeps tea hot", kind: "kitchen", price: 18 },
]);
const found = await products.search("mug", { include_docs: true });
const names = found.hits.map((hit) => hit.doc?.name);
console.log(names.join(", ")); // Enamel mug, Steel mug, Camping stove
```

To search inside your app without a server, stop `talonsearch serve` and open the same index with [`fromConfig`](config.md#opening-an-index-from-the-file-in-your-process).

## The words TalonSearch uses

| Word         | Meaning                                                                                   |
| ------------ | ----------------------------------------------------------------------------------------- |
| Index        | Documents of one kind that are searched together, such as your products. A folder on disk |
| Document     | One thing you can find: a product, an article, a ticket. It has an `id`                   |
| Field        | One part of a document, such as its name                                                  |
| Stored field | A field that is kept and shown with the results, but not searched                         |
| Tenant       | One customer among several who share an index. A filter on it keeps their documents apart |
| Source       | A table or query in your database that fills an index                                     |
| Segment      | Files that hold part of an index. TalonSearch makes and merges them by itself             |

## Next

- Use your own data: [your fields](fields.md), or [fill the index from a database](config.md).
- See what a search can do: [Searching](searching.md).
- Something did not work? See [Troubleshooting](troubleshooting.md).
