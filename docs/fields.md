# Your fields

An index knows each field of your documents by the name that you use, and one list says what each of them is.

```json
{
  "fields": {
    "sku": "text_id code",
    "name": "title",
    "description": "text",
    "brand": "text filter",
    "price": "number",
    "added": "date",
    "shop": "customer",
    "image": "keep"
  }
}
```

```ts
products.search("mug", { filter: { shop: 7, price: { max: 20 } }, sort: ["-added"] });
```

## The words

| Word       | What the field is                                                                                                                                                                             |
| ---------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `id`       | What identifies a document: a whole number. Only needed when the field is not called `id`                                                                                                     |
| `text_id`  | The same, but a text, such as a UUID or a slug                                                                                                                                                |
| `title`    | Searched, and counts most. Results can show it whole, with its matches marked                                                                                                                 |
| `heading`  | Searched, ranked between `title` and `code` (for section headings such as `h2`–`h3`); pairs with `html`                                                                                       |
| `code`     | Searched, and counts nearly as much: a SKU, an email address, a path                                                                                                                          |
| `text`     | Searched. Snippets come from it                                                                                                                                                               |
| `html`     | The same as `text`, for [text with tags](#fields-that-hold-html)                                                                                                                              |
| `private`  | Role-scoped text field: excluded from default search, `allow_typos`, `did_you_mean`, `complete`, and public `include_docs` unless `include_private: true` is passed (supports `private html`) |
| `customer` | Keeps [customers who share an index](#customers-who-share-an-index) apart: a whole number, 0 to 4294967295                                                                                    |
| `filter`   | A text or a yes/no to filter, count and sort by: a brand, a status, tags                                                                                                                      |
| `number`   | The same for numbers, with ranges                                                                                                                                                             |
| `date`     | The same for dates, with ranges and counts for each month                                                                                                                                     |
| `keep`     | Only returned with the results: an image, a link                                                                                                                                              |

- **Several words,** in any order: `"brand": "text filter"` is searched and filtered, `"name": "title html"` is a title with tags, `"sections": "heading html"` is section headings with tags, and `"sku": "text_id code"` can be found by its ID.
- **What goes together:** at most one of `title`, `heading`, `code` and `text`, and at most one of `filter`, `number` and `date`. A field to filter by cannot be `html`. `private` stands apart from `title`, `heading`, `code`, `text`, `id`, `customer`, and filter fields, and pairs only with `html` (`"private html"`). The ID can be a `title`, a `heading` or a `code` too, but no `html`, and `customer` stands alone. An error says what does not go together. To use a value in two such ways, send it in two fields.
- **Several fields** can have the same word. Their texts are searched together, in the order of the list, and each comes back by itself. Only one field is the ID, and at most one the customer.
- **Lists:** a field can have one value or a list, whatever its word is: `"tags": ["hiking", "gear"]`.
- **Every field comes back as you sent it,** with `include_docs: true`, `getDoc` and the rest, and a `null` as `null`. `keep` is only for a field that is nothing else.
- **A field that is not in the list** is refused when a program sends it, and the error has the line to add. In a table of a database it is left out.
- **Without a list,** documents have an `id`, a `title` and a `body`. It is the same as to write `{ "id": "id", "title": "title", "body": "text" }`, and either way an empty or `null` `title` or `body` is left out of what you get back.
- **How much a match counts:** 3 in a `title`, 2.75 in a `heading`, 2.5 in a `code` and 1 in a `text`. The longer form changes that: `"name": { "is": "title", "weight": 5 }`, with any number above 0. Fields with the same word share a weight, and [a search can bring its own](searching.md#options).
- **Loose types:** texts of digits are taken for numbers, and numbers or yes/no values for texts, because database drivers return both.

The list is fixed when the index is made. To change it, make the index again: with a database, `talonsearch sync <index> --rebuild`.

**The order of the list** makes a difference on disk: documents of one customer lie together, then those with the same first `filter`, then by the first `number` or `date`. Filters by these are the fastest, so put the ones you use most first. These fields also put equally good hits in order.

## IDs

- **Numbers** can be whole numbers up to 2^64 - 1. JavaScript rounds those above 9007199254740991, and two documents could then get the same one. So the TypeScript clients refuse larger numbers: use `text_id` and send text. `TalonHttpClient` tells the server with `Content-Type: application/json; numbers=javascript`, and the server makes the check. Send the same from your own JavaScript. Other clients can use all 64 bits, but JavaScript still rounds such IDs when it reads them in results.
- **Texts** can have up to 512 bytes. The index keeps a 64-bit hash of each and checks for clashes: two different IDs with the same hash are refused, never mixed up. Sorting by them has no meaning.
- **From a database,** the kind must fit the column. An index with numbers refuses a table whose ID column has texts, before it reads a row, and the error has the line to change.

## Fields that hold HTML

Texts from an editor, such as a blog post, hold tags and signs written as names: `<p class="lead">Fish &amp; chips</p>`. As a `text`, this post would be found by `lead` and `amp`. As `html`, the index has the text that a reader sees, `Fish & chips`:

```json
{ "fields": { "post_title": "title html", "post_content": "html" } }
```

- **Tags, comments, scripts and styles** are left out. A tag that begins a new line or block, such as `<br>`, `<p>` or `<td>`, parts the words around it. One inside a line, such as `<b>`, does not, so `<b>H</b>ello` is one word.
- **Signs** written as a name or number, such as `&period;`, `&euro;` or `&#8217;`, become the sign.
- **Broken HTML** is no error. What cannot be a tag stays as text: `5 < 6`.
- **What you get back:** the document has your own HTML. Titles with marks and snippets have the text without tags.
- **A tag that was written as text stays text.** `&lt;script&gt;` in a field is `&lt;script&gt;` in a snippet too, and `<script>` with `highlight_escape_html: false`.

## Filtering

Filter by the names of your fields. Several conditions must all hold:

| Filter                                                                | Finds the documents                          |
| --------------------------------------------------------------------- | -------------------------------------------- |
| `{ "brand": "Acme" }`                                                 | with this value                              |
| `{ "brand": ["Acme", "Bolt"] }`                                       | with one of these                            |
| `{ "tags": { "all": ["hiking", "sale"] } }`                           | with all of these, in a field with a list    |
| `{ "brand": { "not": ["Acme", "Bolt"] } }`                            | with none of these, or without a value       |
| `{ "price": { "min": 10, "max": 20 } }`                               | from 10 up to and including 20               |
| `{ "added": "2026-03" }`                                              | of this month. A year or a day works too     |
| `{ "added": { "min": "2026-03-01T09:00:00Z" } }`                      | from this moment on                          |
| `{ "in_stock": true }`                                                | with yes                                     |
| `{ "price": { "exists": false } }`                                    | without a value                              |
| `{ "any": [{ "kind": "public" }, { "kind": "draft", "owner": 42 }] }` | matching at least one branch (OR)            |
| `{ "all": [{ "any": [...] }, { "any": [...] }] }`                     | matching every branch (AND of nested groups) |

- Texts are compared exactly: `"José"` and `"Jose"` are two values, and so are `"Acme"` and `"acme"`.
- **Primary IDs** (your `id` or `text_id` field) can also be filtered by a single ID, an array of IDs, or `{ "not": ... }` (for example `{ "id": [1, 2, 3] }` or `{ "id": { "not": 42 } }`), without duplicating the ID into a second `filter` field.
- An empty list finds nothing. A `null` is an error, and so is a name that the index does not have.
- `any` and `all` must be non-empty arrays of non-empty filter objects (up to 4 levels deep and 64 total branches). If your schema defines a filter field literally named `any` or `all`, that field takes precedence.
- Dates without a time zone are in UTC.
- In a query string, write `brand=Acme`. For lists and ranges, send JSON.

[Counting and sorting](searching.md#counting-values) take the same fields.

## Customers who share an index

Give the field that says whose document it is the word `customer`. Then a search with `{ "shop": 7 }` finds the documents of shop 7 alone, and ranks them by that customer's documents alone.

**The customer must have a value when you name it.** A search or sync with `shop`, but without a value, is refused: `undefined`, `null`, `None`, `NaN`, an empty text, or a list with one of these. So `{ "shop": user.shop }` cannot return every customer's documents when `user.shop` is missing. Leave the name out to search all of them—unless the schema sets `"require_customer_filter": true`, which requires a customer filter on every search, `searchIds`, and `complete` (single customer or array) and refuses requests that omit it while still allowing full-index syncs. Direct stored-document reads by ID (`getDoc` / `getDocs`, `GET /indexes/:name/documents/:id`, and `POST /indexes/:name/documents/get`) remain unscoped and require application-level customer authorization. In a query string, `shop=` is refused too, and so is a filter given twice. This does not cover:

- **Other filters.** In JavaScript, one that is `undefined` is left out, so it can be optional. Customers whose identifiers are texts are a `filter`: check that you have a value before you search.
- **Your own HTTP requests from JavaScript.** `JSON.stringify` drops a name that is `undefined`, and the server cannot see that. `TalonHttpClient` sends the names it dropped in `unset_filters`, beside `filter`, and the server refuses the search if one of them is the customer: `{ "q": "mug", "filter": {}, "unset_filters": ["shop"] }`.

In the `authorize` function of a [search route](search-routes.md), a missing value for any field is an error too, and so is returning nothing, so a missing session value cannot turn into an unfiltered search. The caller then gets a general 500, and `console.error` gets the reason; the same happens when `authorize` throws, or returns a field that the index does not have. Return `{}` where a caller may search everything.

## Types in TypeScript

When the list stands in your code, the compiler knows the rest: the type of a document and of its ID, and what a search can filter, count and sort by.

```ts
const products = TalonNativeIndex.openOrCreate("./products", {
  schema: { fields: { name: "title", brand: "filter", price: "number" } },
});
products.search("mug", { filter: { price: { max: 20 } } });
products.search("mug", { filter: { name: "Mug" } }); // error: a title is none to filter by
```

For an index that is opened by its folder or over HTTP, name the types yourself: `client.index<Product, string>("products")` for documents of the type `Product` with text IDs.

## Other settings

```json
{
  "fields": { "name": "title", "description": "text" },
  "language": "english",
  "synonyms": [["writeup", "warning", "disciplinary"]]
}
```

- **`language`:** whose word endings a search ignores, so that `mugs` finds `mug`. `"english"` when left out, `"none"` for words only as they are written, or `arabic`, `catalan`, `czech`, `danish`, `dutch`, `estonian`, `finnish`, `french`, `german`, `greek`, `hindi`, `hungarian`, `indonesian`, `italian`, `lithuanian`, `norwegian`, `persian`, `polish`, `portuguese`, `romanian`, `russian`, `serbian`, `spanish`, `swedish`, `tamil`, `turkish` or `ukrainian`. English also knows 46 irregular plurals, such as `children`, `women`, `mice` and `indices`, but not irregular verbs, such as `wrote`: use `synonyms` for those you need. A German index also reads `ae`, `oe` and `ue` as `ä`, `ö` and `ü`, so `mueller` finds `Müller`; this works for whole words, not for `muell*`. Chinese, Japanese and Korean (CJK) text is always tokenized with overlapping character bigrams regardless of `language`.
- **`synonyms`:** groups of words that a search takes for each other. All groups of one word together can have up to 1,024 words.
- **`typed_words_first`:** with `true`, a document that has a word just as it was typed counts more than one with another form of it, so for `running` those with `running` mostly come before those with only `run` or `runs`. It finds the same documents. It is off when left out. The index gets 1 to 3% larger and takes a little longer to write and to search. It works in searches for plain words by relevance, also in one field, with `AND` or with [`allow_typos`](searching.md#allowing-typing-mistakes), but not with phrases, parentheses, prefixes or parts of words. Capitals and accents make no difference. A search can turn it off: [`typed_words_first: false`](searching.md#the-form-that-was-typed-first).
- **`require_customer_filter`:** with `true`, every search, `searchIds`, and `complete` (including multi-index searches) must filter by the index's `customer` field, refusing requests that omit `filter` or leave the customer out. Requires a `customer` field in `fields`. Full-index syncs remain allowed. Direct stored-document reads by ID (`getDoc` / `getDocs`, `GET /indexes/:name/documents/:id`, `POST /indexes/:name/documents/get`) are unscoped and still need application-level customer authorization. Off when left out.
