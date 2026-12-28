# Your fields

An index searches three text fields, has four built-in filters, and identifies documents by `id`. [Filters of your own](#filters-of-your-own), such as a price or a brand, come on top:

| Engine field | Type                | Role                                                        |
| ------------ | ------------------- | ----------------------------------------------------------- |
| `id`         | integer or string   | Required and unique. Strings need `"id_type": "string"`     |
| `title`      | text                | Searched, counts most (`3.0×`)                              |
| `code`       | text                | Searched (`2.5×`): a SKU, slug or email                     |
| `body`       | text                | Searched (`1.0×`), source of highlighted snippets           |
| `tenant_id`  | integer, 0 to 2³²−1 | Filter and facet: customer, account or workspace            |
| `category`   | text                | Filter and facet: record type                               |
| `status`     | text                | Filter and facet: lifecycle state                           |
| `year`       | integer or ISO date | Range filter, facet and sort. A date is indexed by its year |

Without a mapping, documents use these names directly, and only `id` is required.

## Mapping your names

`fields` maps your names onto the engine's. Searches, filters and returned documents then use yours:

```json
{
  "fields": {
    "id": "uuid",
    "title": "name",
    "body": ["summary", "description"],
    "tenant_id": "account_id",
    "status": "state",
    "year": "created_at"
  },
  "stored": ["price", "summary", "description"],
  "id_type": "string"
}
```

```ts
products.search("@name mug", { filter: { account_id: 7, state: ["active", "new"] } });
```

- **Joining fields:** `title`, `code` and `body` accept a list. The joined text is one field for searching. Results return it as `body` unless every part is also in `stored`; then they return the parts.
- **`stored`:** extra fields, of any JSON type, kept with the document and returned with it. They are not searched or filtered. To search a list of tags, see [searching tags](#searching-tags).
- **`unknown_fields`:** what happens to a field you neither mapped nor stored. `"error"` (the default) rejects the document, `"ignore"` drops the field, `"store"` keeps it.
- **Large integer IDs:** an ID can be any whole number up to 2^64 - 1, but JavaScript rounds those above 9007199254740991, and two documents could then get the same one. The TypeScript clients therefore refuse larger numbers: use `id_type: "string"` and send text. `TalonHttpClient` tells the server with `Content-Type: application/json; numbers=javascript`, and the server makes the check. Send the same from your own JavaScript. Other clients can use all 64 bits, but JavaScript still rounds such IDs when it reads them in results.
- **`id_type: "string"`:** IDs up to 512 bytes. The index keeps a 64-bit hash of each and checks for clashes; two different IDs with the same hash are refused, never mixed up. Sorting by `id_asc` or `id_desc` is not meaningful for these.
- **Text identifiers for customers:** `tenant_id` holds whole numbers. If your account IDs are text, map them to `category` or `status`.
- **`html`:** fields that hold HTML, see [Fields that hold HTML](#fields-that-hold-html).
- **Loose types:** digit strings are accepted for numbers, and numbers or booleans for text, because database drivers return both.

- **Clear names:** a filter field cannot read a name the engine uses for a different filter, such as `category` from `tenant_id`. Creating that index is an error.

These settings are fixed when an index is created. Opening it with different ones is an error, so rebuild the index to change them.

## Fields that hold HTML

Texts from an editor, such as a blog post, hold tags and signs written as names: `<p class="lead">Fish &amp; chips</p>`. Without help, a search for `lead` or `amp` finds this post. Name such fields in `html`, and the index has the text that a reader sees, `Fish & chips`:

```json
{
  "fields": { "title": "post_title", "body": "post_content" },
  "html": ["post_title", "post_content"]
}
```

- **Tags, comments, scripts and styles** are left out. A tag that begins a new line or block, such as `<br>`, `<p>` or `<td>`, parts the words around it. One inside a line, such as `<b>`, does not, so `<b>H</b>ello` is one word.
- **Signs** written as a name or number, such as `&period;`, `&euro;` or `&#8217;`, become the sign.
- **Broken HTML** is no error. What cannot be a tag stays as text: `5 < 6`.
- **Which fields:** any of `title`, `code` and `body`, or of your fields that feed them. It works for every way in: writes, `sync`, files, databases and HTTP.
- **What you get back:** snippets show the text without tags. Documents return it too, unless the field is also in `stored`: then you get your own HTML back. Do that if you write documents back that you read from the index, because a text that is cleaned twice loses what looked like a tag the second time, such as `<b>` in a page about HTML.
- **Escape it like any text before you put it in a page.** `&lt;script&gt;` in a field is `<script>` in the index and in a snippet.

## Searching tags

A product with `"tags": ["hiking", "gear"]` is found by `hiking` only if `tags` is part of a searched field. With every part of `body` in `stored`, results return `tags` as the list it was:

```json
{
  "fields": { "body": ["body", "tags"], "category": "kind" },
  "stored": ["price", "body", "tags"]
}
```

| You want to                               | Put the field in                                                  |
| ----------------------------------------- | ----------------------------------------------------------------- |
| Find documents by its words               | `title`, `code` or `body` in `fields`. It can be a text or a list |
| Get it back with results, such as a price | `stored`. That alone does not make it searchable                  |
| Filter on it, count it, sort by it        | `filters`: up to 128 texts, numbers, dates and yes/no values      |
| Keep customers apart                      | `tenant_id` in `fields`                                           |

## Filters of your own

`filters` names your fields and what they hold: `"text"`, `"number"`, `"date"` or `"boolean"`. Searches can then filter, count and sort by them, and results return them.

```json
{
  "fields": { "title": "name", "body": "description" },
  "filters": {
    "brand": "text",
    "colors": "text",
    "price": "number",
    "added_at": "date",
    "in_stock": "boolean"
  }
}
```

```json
{
  "id": 1,
  "name": "Enamel mug",
  "brand": "Acme",
  "colors": ["red", "blue"],
  "price": 12.5,
  "added_at": "2026-03-01",
  "in_stock": true
}
```

A list, such as `colors`, gives a document several values. In the `filter` of a search:

| Filter                                     | Finds                                         |
| ------------------------------------------ | --------------------------------------------- |
| `{ "brand": "Acme" }`                      | This value, with the same capitals            |
| `{ "colors": ["red", "black"] }`           | At least one of these                         |
| `{ "colors": { "all": ["red", "blue"] } }` | All of these                                  |
| `{ "colors": { "not": "black" } }`         | None of these, also documents without a color |
| `{ "price": { "min": 10, "max": 20 } }`    | From 10 to 20, both included                  |
| `{ "added_at": "2026-05-14" }`             | That whole day. `"2026-05"` is the month      |
| `{ "added_at": { "min": "2026-05" } }`     | From the start of May on                      |
| `{ "brand": { "exists": false } }`         | Documents without a brand                     |

**Count** what a search found with `facets`. The answer has the result in `counts`:

| `facets`                                      | Counts                                                    |
| --------------------------------------------- | --------------------------------------------------------- |
| `["brand"]`                                   | The 10 most common brands                                 |
| `[{ "field": "brand", "limit": 50 }]`         | The 50 most common ones, 1,000 at most                    |
| `[{ "field": "price", "buckets": [15, 20] }]` | Below 15, from 15 to below 20, and from 20 on             |
| `[{ "field": "added_at", "every": "month" }]` | Each month. Also `hour`, `day`, `week`, `quarter`, `year` |

A count leaves out the filter on its own field, so a page can still offer the other brands beside the chosen one.

**Sort** with `"sort": ["price", "id"]`, and `-` for the largest or latest first: `"-added_at"`. When the order ends with `id`, a full page brings `next`. Send that as `after` to get the page after it, however far down the list.

These work in every language, over HTTP and in `talonsearch search --request`. In Go, give the filters in `Fields` of the `FilterSpec`. Changing `filters` on an index that exists means [making it again](troubleshooting.md#was-built-with-a-different-).

## Filtering

Filter by the built-in fields with your name for them, or with the engine's:

| Filter                                           | Matches                     |
| ------------------------------------------------ | --------------------------- |
| `{ "account_id": 7 }`                            | One value                   |
| `{ "account_id": [7, 8] }`                       | Any of several              |
| `{ "state": { "not": ["draft", "archived"] } }`  | Anything else               |
| `{ "created_at": { "min": 2024, "max": 2026 } }` | A range of years, inclusive |

An empty list matches nothing. Setting the same field twice, through its two names, is an error, and so is a `null` value on an index with your own field names.

**The tenant must have a value when you name it.** A search or sync with `tenant_id`, `tenant_ids` or your own name for it, but without a value, is refused: `undefined`, `null`, `None`, `NaN`, an empty string, or a list with one of these. So `{ "account_id": user.account }` cannot return every customer's documents when `user.account` is missing. Leave the key out to search all of them. In a query string, `account_id=` is refused too, and so is a filter given twice. This does not cover:

- **Other filters.** In JavaScript, one that is `undefined` is left out, so it can be optional. If you keep text identifiers for customers in `category` or `status`, check that you have one before you search.
- **Go.** A nil `TenantID` or `TenantIDs` in `FilterSpec` means that no tenant was given. Check the pointer first, or give the tenant in `Fields`, where a nil value is an error.
- **Your own HTTP requests from JavaScript.** `JSON.stringify` drops a key that is `undefined`, and the server cannot see that. `TalonHttpClient` sends the names it dropped in `unset_filters`, beside `filter`, and the server refuses the search if one of them is the tenant: `{ "q": "mug", "filter": {}, "unset_filters": ["account_id"] }`.

In `authorize`, a missing value for any field is an error too, and so is returning nothing, so a missing session value cannot turn into an unfiltered search. The caller then gets a general 500, and `console.error` gets the reason; the same happens when `authorize` throws, or returns a field that the index does not have. Return `{}` where a caller may search everything.

## Index settings (`schema.json`)

```json
{
  "stemmer": "english",
  "weight_title": 3.0,
  "weight_code": 2.5,
  "weight_body": 1.0,
  "docstore_block_size": 8,
  "synonyms": [["writeup", "warning", "disciplinary"]]
}
```

- `fields`, `stored`, `html`, `id_type`, `unknown_fields`: see [Your fields](#your-fields).
- `"stemmer"`: `"english"` (default), `"none"` (recommended for exact SKU/username/admin indexes), or any of 18 Snowball languages (`arabic`, `danish`, `dutch`, `english`, `finnish`, `french`, `german`, `greek`, `hungarian`, `italian`, `norwegian`, `portuguese`, `romanian`, `russian`, `spanish`, `swedish`, `tamil`, `turkish`). English also knows 46 irregular plurals, such as `children`, `women`, `mice` and `indices`, but not irregular verbs, such as `wrote`: use `synonyms` for those you need. A German index also reads `ae`, `oe` and `ue` as `ä`, `ö` and `ü`, so `mueller` finds `Müller`; this works for whole words, not for `muell*`.
- `"docstore_block_size"`: `4`, `8` (default), or `16` docs per compressed Zstd block to trade snippet/`getDoc` decode latency against disk size.
