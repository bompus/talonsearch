# Search in the browser

The whole engine can run in a web page: no server, and nothing that a visitor types leaves the browser. It suits a few thousand to about 100,000 documents that the visitor may see all of, such as a product list, a manual, or somebody's own notes. For more documents, or when visitors may not see everything, use a [search route](search-routes.md).

```ts
import { TalonBrowserIndex } from "talonsearch/browser";

const products = await TalonBrowserIndex.openOrCreate("products", {
  schema: { fields: { name: "title", brand: "text filter", price: "number" } },
});

const { documents } = await products.stats();
if (documents === 0) {
  await products.sync(await (await fetch("/products.json")).json());
}

const { hits } = await products.search("enamel mug", { filter: { price: { max: 20 } } });
```

- **The page stays smooth** during a search or a large write, because the index is in a web worker.
- **The next visit needs no download of the documents.** The browser keeps them, and the engine indexes them again when the page opens the index.
- **The calls, options and answers** are those of the other clients: [searching](searching.md), [writing](documents.md) and [your fields](fields.md) apply as they are. Every call returns a promise.

## The calls

| Call                                                             | What it does                                                                  |
| ---------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| `openOrCreate(name, opts)`                                       | Opens the index that this browser keeps under `name`, or makes an empty one   |
| `createEmpty(opts)`                                              | An index that is gone with the page and keeps nothing                         |
| `openBundle(source, opts)`                                       | Opens a pre-built read-only `.tsb` bundle from a URL, `ArrayBuffer`, or bytes |
| `deleteIndex(name)`                                              | Deletes what is kept, for example when somebody logs out                      |
| `upsert`, `update`, `delete`, `sync`                             | Resolve once the change can be found and is kept                              |
| `persist()`                                                      | Waits until earlier writes survive a power loss                               |
| `search`, `searchStructured`, `msearch`, `searchIds`, `complete` | Search, as in the other clients; also take `signal?: AbortSignal`             |
| `getDoc`, `getDocs`                                              | Documents by their ID                                                         |
| `stats()`                                                        | The schema, the number of documents and the memory of the engine in bytes     |
| `close()`                                                        | Ends the worker and gives its memory back. What is kept stays                 |

`flush`, `compact`, `searchIndexes` and `completeIndexes` are not there.

## Add it to your site

`npm install` the package as for [TypeScript](install.md#typescript-and-javascript). The engine is a file of WebAssembly beside the JavaScript, which the browser loads when the first index opens.

| You build with       | What to do                                                              |
| -------------------- | ----------------------------------------------------------------------- |
| Vite, webpack        | Nothing. They find the worker and the engine by themselves              |
| esbuild, Rollup, Bun | Leave the package out of the bundle and serve its files, as shown below |
| No build step        | The same                                                                |

Copy the `.js` and `.wasm` files to your site, and tell the browser where they are:

```bash
mkdir -p public/talonsearch/browser
cp node_modules/talonsearch/dist/*.js node_modules/talonsearch/dist/*.wasm public/talonsearch/
cp node_modules/talonsearch/dist/browser/*.js public/talonsearch/browser/
```

```html
<script type="importmap">
  { "imports": { "talonsearch/browser": "/talonsearch/browser.js" } }
</script>
```

The bundler has to leave `talonsearch/browser` as it is: `--external:talonsearch/browser` in esbuild, `--external talonsearch/browser` in Rollup and Bun.

- **Content security policy:** the page needs `script-src 'self' 'wasm-unsafe-eval'`, and `connect-src 'self'` to load the engine. With an import map in the page, allow that by its hash or a nonce. It works without `unsafe-eval` and without the headers for cross-origin isolation.
- **The type of the file:** serve `.wasm` as `application/wasm`. With another type it works too, but starts later, because the file is then asked for a second time.
- **Compression:** let your server send the `.wasm` with Brotli or gzip.

## Custom asset URLs, main-thread mode, and cancelling queries

Static sites and content-hashed deploys can tell `openOrCreate` or `createEmpty` where the worker and WebAssembly files live, pass a pre-compiled `WebAssembly.Module`, or run an in-memory index on the main thread:

| Option       | Type                 | What it does                                                                                           |
| ------------ | -------------------- | ------------------------------------------------------------------------------------------------------ |
| `wasmUrl`    | `string \| URL`      | Custom URL for the `.wasm` file instead of the bundled default                                         |
| `workerUrl`  | `string \| URL`      | Custom URL for `browser-worker.js` when running in a web worker                                        |
| `wasmModule` | `WebAssembly.Module` | Pre-compiled module to instantiate instead of fetching a `.wasm` file; takes precedence over `wasmUrl` |
| `worker`     | `boolean`            | Run in a web worker (`true`, default) or directly on the main thread (`false`, `createEmpty` only)     |
| `cjk`        | `boolean`            | Search inside [Chinese, Japanese and Korean text](#chinese-japanese-and-korean) (default `false`)      |

```ts
import { TalonBrowserIndex } from "talonsearch/browser";

const products = await TalonBrowserIndex.openOrCreate("products", {
  schema: { fields: { name: "title", price: "number" } },
  workerUrl: "/assets/browser-worker.8f2a1b.js",
  wasmUrl: "/assets/talonsearch-en.9c3d4e.wasm",
});
```

When you pass `wasmUrl` or `wasmModule`, `talonsearch/browser` uses it directly instead of looking for the default bundled `.wasm` files. For non-English stemming languages, point `wasmUrl` or `wasmModule` at the full `talonsearch.wasm` build.

- **Pre-compiled module:** compile once with `WebAssembly.compileStreaming(fetch(url))` and pass `wasmModule` to `openOrCreate` (cloned into the worker) or `createEmpty` (worker or main thread).
- **Main-thread mode (`worker: false`):** `TalonBrowserIndex.createEmpty({ worker: false, ... })` runs `WasmEngine` directly on the main thread without spawning a worker. `openOrCreate` refuses `worker: false` with a `TypeError` because IndexedDB persistence runs in a web worker.
- **Cancelling queries (`signal`):** pass `signal?: AbortSignal` to `search`, `searchStructured`, `msearch` (either in the second argument `{ signal }` or on individual items), `searchIds`, or `complete`. If the signal is already aborted or aborts while the worker request is in flight, the returned promise rejects immediately with `signal.reason` (or an `AbortError` `DOMException`), removes its listener, and leaves the worker running for subsequent queries.

### Static-site indexing

For static HTML or Markdown documentation sites, `talonsearch index-site` extracts pages and `<h2>`/`<h3>` sections without a custom crawler script:

```bash
# Build a new TalonSearch index on disk:
talonsearch index-site ./dist --out ./site-index --base-url /docs

# Or emit JSON for TalonBrowserIndex.sync():
talonsearch index-site ./dist --base-url /docs --json > public/search-docs.json
```

Load the generated JSON with the matching site schema (every document carries a URL-derived string `id`, so set `id: "text_id"`):

```ts
import { TalonBrowserIndex } from "talonsearch/browser";

const docs = await TalonBrowserIndex.openOrCreate("docs", {
  schema: {
    fields: {
      id: "text_id",
      title: "title",
      section: "title",
      code: "code",
      body: "text",
      url: "filter",
      page_url: "filter",
    },
  },
});

await docs.sync(await (await fetch("/search-docs.json")).json());
```

Pass `--exclude <path>` (repeatable) to skip directories or paths, `--language <lang>` to set the stemmer, or `--no-sections` to emit one document per page.

## What is kept

The documents are in the browser's own storage (IndexedDB), under the name you gave. All pages of one site share them; other sites cannot read them.

- **A write is kept once its promise resolves.** When the tab is closed before that, the index has all of it or nothing. An input of more than 20,000 documents or 16 million characters is written in several such parts, but `sync` always in one.
- **Several tabs** can have the same index open and write to it. A write first takes in what the others wrote, and tabs that only search follow within moments.
- **Browsers may delete it.** They clear the storage of sites when the disk is nearly full, and Safari also after seven days of use without a visit. So keep the original somewhere else, and fill an empty index again, as in the example. `navigator.storage.persist()` asks the browser to keep it.
- **With other `fields`,** the kept documents are indexed by the new list. If one does not fit, opening fails with `schema_changed` and deletes nothing.

## Bring it up to date

`sync` with all documents writes only what changed. To send less, ask your server for the documents that changed since the last visit, and pass them to `upsert` and `delete`.

## Pre-built read-only bundles

For static docs sites, blogs, and offline web apps, build the index once at deploy time with `talonsearch bundle` (or `TalonNativeIndex.writeBundle(path)`) and ship a single `.tsb` file:

```bash
talonsearch bundle ./my-index public/search.tsb
```

```ts
import { TalonBrowserIndex } from "talonsearch/browser";

const docs = await TalonBrowserIndex.openBundle("/search.tsb");
const { hits } = await docs.search("getting started", { highlight: true });
```

- **No re-indexing in the browser:** the bundle already holds the compacted postings, front-coded dictionary, zstd-compressed stored documents, filters, and sort columns.
- **Verified on load:** every entry carries a CRC-32 checksum; truncated or corrupted downloads fail cleanly with `code: "invalid_bundle"`.
- **Read-only:** write methods (`upsert`, `update`, `delete`, `sync`, `persist`) reject with `code: "read_only"`, and `index.isReadOnly` is `true`.
- **Create-only export:** `talonsearch bundle` and `writeBundle` write only to a new path outside the source index directory (refusing existing files, symlinks, and private indexes/companions).
- **An engine of its own:** `openBundle` loads one that only reads bundles; see [Which engine a page downloads](#which-engine-a-page-downloads).

## Which engine a page downloads

The package has four engines and loads the smallest one that can do the work. The call and the language decide, and for Chinese, Japanese and Korean (CJK) text one option.

| You call                       | Language                             | File                         | Download (KiB, Brotli) |
| ------------------------------ | ------------------------------------ | ---------------------------- | ---------------------: |
| `openOrCreate` / `createEmpty` | English, `"none"` or none            | `talonsearch-en.wasm`        |                    508 |
| `openOrCreate` / `createEmpty` | Any other, or with `cjk: true`       | `talonsearch.wasm`           |                    625 |
| `openBundle`                   | English or `"none"`, no CJK words    | `talonsearch-bundle-en.wasm` |                    560 |
| `openBundle`                   | Any other, CJK words, or `cjk: true` | `talonsearch-bundle.wasm`    |                    677 |

So the question is only where the index is made:

- **`openOrCreate` or `createEmpty`** when the page or the user adds, changes or deletes documents. This engine cannot open a `.tsb` file.
- **`openBundle`** when a build makes the index and the page only searches it. This engine cannot write.

### Chinese, Japanese and Korean

Pass `cjk: true` when your documents have Chinese, Japanese or Korean text that visitors search:

```ts
const products = await TalonBrowserIndex.openOrCreate("products", {
  schema: { language: "none", fields: { name: "title" } },
  cjk: true,
});
```

- **With it,** searches find text inside a run of such characters, as [on a server](searching.md): `東京` finds `東京タワー`.
- **Without it,** the smaller engine takes each run as one word, together with letters that touch it. `東京タワー` and `東京*` find `東京タワー`, but `東京` and `タワー` do not, and `rust` does not find `Rust検索`. No error says so, because the engine cannot know what visitors will look for.
- **With a `language` other than English or `"none"`,** and in a bundle with such words, it is always on. A bundle says itself whether it has some.
- **A bundle without such words** takes the smaller engine, where a visitor's `Rust検索` is one word and finds nothing. `openBundle(url, { cjk: true })` splits it, so that `Rust guide` is found.
- **You can change it later.** What the browser keeps is the same with and without it.
- **With your own `wasmUrl` or `wasmModule`,** `cjk: true` needs `talonsearch.wasm`. Opening fails with `invalid_request` when the engine cannot do it.

Every engine has all other search features. Bundlers copy all four files, and a page downloads only the one it uses. If you serve the files yourself, serve all four. When an `-en` file is missing, the page takes the one for every language. If you pass `wasmUrl` or `wasmModule`, take `talonsearch-en.wasm` or `talonsearch.wasm`.

## When something goes wrong

A wrong call throws the same errors as the other clients. These have a `code`:

| `code`                | When                                                                               | What to do                                              |
| --------------------- | ---------------------------------------------------------------------------------- | ------------------------------------------------------- |
| `invalid_request`     | The engine refuses a document, a filter or an option                               | The message names what is wrong                         |
| `invalid_bundle`      | A `.tsb` bundle failed to download, is truncated, corrupted, or from a newer build | Check the URL or rebuild the bundle                     |
| `read_only`           | A write method was called on a pre-built bundle index                              | Open with `openOrCreate` or `createEmpty` to write      |
| `storage_full`        | The browser has no more room for the site. Nothing of this write is kept or found  | Delete documents, or use `createEmpty`                  |
| `storage_unavailable` | The browser refuses storage, as in some private windows                            | Use `createEmpty`                                       |
| `schema_changed`      | Kept documents do not fit the new fields, or another tab opened it with other ones | `deleteIndex` and fill it again, or load the page again |
| `index_deleted`       | Another tab deleted the index, or the user cleared the site's data                 | Open it again                                           |
| `engine_stopped`      | The engine could not start, or ran out of memory                                   | A kept index starts again by itself. Open others again  |

## Limits

How long a page needs at the next visit until all kept documents can be found, and how much memory the browser takes for it:

| Documents | Chromium (s) | Firefox (s) | WebKit (s) | Chromium (MiB) | Firefox (MiB) | WebKit (MiB) |
| --------: | -----------: | ----------: | ---------: | -------------: | ------------: | -----------: |
|     1,000 |         0.04 |        0.05 |       0.04 |             55 |            70 |           68 |
|    10,000 |         0.12 |        0.16 |       0.12 |            102 |           120 |          117 |
|    50,000 |         0.46 |        0.58 |       0.47 |            198 |           230 |          230 |
|   100,000 |         0.86 |        1.07 |       0.94 |            331 |           361 |          382 |

- **Download:** 508 to 677 KiB with Brotli, and 648 to 883 KiB with gzip, for [the engine that the page needs](#which-engine-a-page-downloads). It compiles in under 10 ms (3.2 ms in Chromium on a fast desktop computer).
- **Searches** take under 1 ms each at all these sizes, with the way to the worker and back.
- **The first visit** takes about as long as the next ones, and the download of your documents on top.
- **More documents:** 500,000 worked in one run, but the next visit took about 5 s and 1 GB of memory. So we suggest 100,000 at most.
- **Phones** are slower and give a page less memory. We have not measured any yet, so try yours first.

The documents are those of [the benchmarks](benchmarks.md), about 640 bytes each. Medians of 9 visits (memory: 6), each in a browser that was started again, on a fast desktop computer with Linux: Chromium 161, Firefox 162 and WebKit 27.2, on 2026-12-28. Other programs were running. `bun bench/browser/run.ts --engines talonsearch --docs 1000,10000,50000,100000` does the same, and [bench/results/browser.json](../bench/results/browser.json) has every run.

### Static sites: the package and the pre-built bundle, measured

At 10,000 of the same documents in Chromium on 2027-01-01, medians as in [the comparison](comparison.md#in-the-browser-measured):

| Measure                        | Package | Pre-built bundle |
| ------------------------------ | ------: | ---------------: |
| Download total ↓ (KiB, Brotli) |     727 |             1711 |
| Next-visit open ↓ (ms)         |     106 |               25 |
| Memory ↓ (MiB)                 |   103.3 |             50.3 |

The bundle downloads more — the `.tsb` is 1128 KiB against 196 KiB of documents, on 531 KiB of runtime for the package and 583 KiB for the bundle — and never re-indexes in the page. Its searches take 0.02 to 0.05 ms across six query kinds, against 0.03 to 0.10 ms for the package. The full five-engine table, with ranges and match counts, is in [the comparison](comparison.md#in-the-browser-measured); [bench/results/browser-compare.json](../bench/results/browser-compare.json) has every run, and `bun bench/browser/run.ts --engines talonsearch,talonsearch-bundle,minisearch,orama,sqlite --browsers chromium --docs 10000 --rounds 3` (after the builds in its header) does the same.
