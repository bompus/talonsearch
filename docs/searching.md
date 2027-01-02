# Searching

- **Ranked multi-field search:** BM25F scoring with [weights](#options) for each field, `3×` title-weighted proximity, and `2.5×` title-phrase boosts.
- **Rare words count more:** with a filter on one [`customer`](fields.md#customers-who-share-an-index), what is rare is counted in that customer's documents alone. A word that every document of one customer has says little there, however rare it is elsewhere. With several customers in the filter, or without such a filter, all documents of the index count. Scores of the two kinds of search do not compare.
- **Query operators:** default OR with proximity (or `default_operator: "and"`), `AND`, `OR`, exclusion (`-term` / `NOT`), parentheses, field scopes (`@name`, `@(name,sku)`), and match-all (an empty text or `*`), also between phrases, prefixes, substrings and typos.
- **Phrases, prefixes, substrings, and typos:** exact and slop phrases (`"a b"~3`), prefix (`pol*`), single and multi-term infix (`*sub*`, `*ab*|*cd*`, `*ab* *cd*`), edit-distance 1–2 fuzzy (`term~1`), [typing mistakes](#allowing-typing-mistakes) in any word (`allow_typos: true`), and "Did you mean" (`suggest_spelling: true`).
- **28 stemmer languages + synonyms:** Snowball stemmers for European languages, Arabic, Hindi, Indonesian, Persian, Tamil and Turkish, plus `"none"` for exact SKU/admin matching and query-time synonyms.
- **The form that was typed can count more:** in an index with the setting [`typed_words_first`](#the-form-that-was-typed-first), `running` ranks documents with `running` above those with only `runs`.
- **Accents make no difference:** `jose` finds `José`, and `josé` finds `Jose`. See [Accents](#accents).
- **Your own fields** to [filter](fields.md#filtering), [count](#counting-values), [sort](#sorting-and-pages) and [group](#grouping-results) by: texts, numbers, dates and yes/no.
- **Snippets, hydration, and explanations:** [the best part of the text and the whole title with their matches marked](#snippets-and-highlighted-titles) (`highlight: true`), one-round-trip `include_docs: true`, [pages](#sorting-and-pages), and `explain: true` score breakdowns.
- **Live durability:** single-writer `writer.lock`, WAL updates, flushes and merges in the background, and zero-IPC shared-memory live reads.

## Query syntax

| Typed                                      | Finds                                                                                              |
| ------------------------------------------ | -------------------------------------------------------------------------------------------------- |
| `paid leave`                               | any of the words. Documents with both, close together and in the title, come first                 |
| `overtime AND california`                  | both words                                                                                         |
| `overtime OR leave`, `overtime \| leave`   | either word                                                                                        |
| `family -overtime`, `policy NOT draft`     | documents without the word, in any field                                                           |
| `"paid family leave"`                      | the words next to each other, in this order                                                        |
| `"family leave"~3`                         | the same with up to 3 words in between, 32 at most                                                 |
| `"*mily leav*"`                            | this piece of text wherever it stands: the first word can be cut at its start, the last at its end |
| `pol*`                                     | every word that starts with this                                                                   |
| `*ueen*`                                   | every word with this part, of two letters or more                                                  |
| `atendance~1`, `atendance~2`, `~atendance` | the word with one typo, or with two                                                                |
| `@name mug`, `@(name,sku) mug`             | the word in these fields, with the names of your fields                                            |
| `*`, or an empty text                      | everything, to filter, sort or count                                                               |

All of these go together:

| Typed                                  | Finds                                                                   |
| -------------------------------------- | ----------------------------------------------------------------------- |
| `"paid leave" AND california`          | the phrase, and the word                                                |
| `"paid leave" california`              | the phrase. Documents with `california` come higher                     |
| `"paid leave" OR "sick leave"`         | either phrase                                                           |
| `(nurse OR doctor) AND california`     | `california`, and one of the two                                        |
| `nurse OR doctor AND california`       | `nurse`, or both `doctor` and `california`                              |
| `"paid leave" AND over* AND NOT texas` | the phrase and a word that starts with `over`, without `texas`          |
| `handbook -"old draft" -draf*`         | `handbook`, without the phrase and without words that start with `draf` |
| `@title handbook AND @text california` | `handbook` in the title, and `california` in the text                   |

- **`AND` comes before `OR`.** Parentheses change that. They open at the start of a word and close at its end, so `f(x)` is two words.
- **Only `AND`, `OR` and `NOT` in capitals are signs.** `this and that` has three words.
- **A space means `AND` beside an `AND`, and `OR` beside an `OR`.** `overtime AND california policy` needs all three.
- **With neither of them,** phrases and parts of words must be there. Words, `start*` and `typo~1` need not be, but they raise a document; without a phrase or a part beside them, one is enough. So `"paid leave" "sick leave"` needs both phrases. A group in parentheses is like a phrase if it has one, and like a word if not.
- **`-` and `NOT` leave out one thing,** a word, phrase or pattern, in every field. In parentheses they leave out each of several: `handbook -(memo form "old plan")` has none of the three. `-(@title draft memo)` looks only in the title. No other sign works in these parentheses.
- **What is excluded is left out of the whole list it stands in.** For one side of an `OR`, use parentheses: `nurse OR (doctor -intern)`.
- **`@name` takes the names of your fields.** The index keeps four groups of words, of all fields that are a `title`, a `heading`, a `code` or a `text`. So the name of a field works when it is the only one in its group, and `@title`, `@heading`, `@code` and `@text` search a whole group.
- **`@field` holds until the next `@field` or the closing parenthesis.** `@(title,heading,code,text)` goes back to all fields.
- **Punctuation inside a word splits it.** `e-mail AND policy` needs `e`, `mail` and `policy`.
- **Possessive `'s` and `’s`:** a trailing `'s` or `’s` at the end of a word is stripped when indexing and searching, so `children's shoes` matches `children shoes` and `"children's shoes"` matches `"children shoes"` (and vice versa). Contractions such as `don't` and `o'clock` stay as before.
- **Chinese, Japanese and Korean (CJK) bigrams:** contiguous Han/Kanji, Hiragana, Katakana (including halfwidth Katakana) and Hangul runs are split into overlapping 2-character bigrams (or a single unigram for a 1-character run) and split cleanly at CJK/non-CJK boundaries. Searching `東京` finds `東京タワー`, `検索` finds `検索エンジン`, `서울` finds `서울특별시`, and mixed text like `Rust検索エンジンv2` splits into `rust`, its CJK bigrams, and `v2`. Quoted phrases (`"東京タワー"`) require every bigram in order, `default_operator: "and"` requires every bigram to be present, and highlighting merges overlapping matching bigrams into a single `<mark>...</mark>`. In a web page this needs [`cjk: true`](browser.md#chinese-japanese-and-korean).
- **Requiring every word by default (`default_operator`):** pass `default_operator: "and"` (instead of the default `"or"`) on any text search (`search`, `searchIds`, `searchIndexes`, HTTP `GET`/`POST`, `talonsearch/handler`) so space-separated words and punctuation-split tokens like `foo-bar` are joined with `AND` unless an explicit `OR` or `|` separates them. `a b OR c d` means `(a AND b) OR (c AND d)`, and `(a OR b) c` means `(a OR b) AND c`. A structured query (`query: { kind: ... }`) sets `require_all` itself and refuses `default_operator`.
- **Search-as-you-type prefix on the last word (`prefix_last_term`):** pass `prefix_last_term: true` on any text search (`search`, `searchIds`, `searchIndexes`, HTTP `GET`/`POST`, `talonsearch/handler`) so a trailing plain word of at least 2 letters (with no trailing space) matches both exact/stemmed forms (and synonyms) and longer words starting with it, ranking exact/stemmed hits ahead of prefix-only hits without needing a `*` suffix or client-side query rewriting. Trailing whitespace, single-letter words, quoted phrases, exclusions, and explicit wildcards/typos stay untouched. While the trailing prefix matches at least one word in the index, `allow_typos` and `suggest_spelling` stay off for that partial tail (while still correcting earlier completed words); if the trailing prefix matches zero dictionary words, it falls back to `allow_typos` and `suggest_spelling` so a single search box handles both live prefixes and trailing typos. A structured query refuses `prefix_last_term`.

More about patterns:

- **Every form of a matching word:** a prefix, substring or typo finds a word with every form of it, as a search without them does: `leavin*`, `*eaving*` and `leavinx~1` match `leaving`, so they also find documents that only have `leave`. One document with `leaving` anywhere in the index is enough for that, also one outside your filter. In a search of `@title` or `@code`, that document must have it in its title or code; in `@heading`, in its heading. `"language": "none"` turns that off. So customers who share an index can sometimes tell that another one uses a certain word, though never see a document outside their filter. Give customers who must not learn even that an index each.
- **A piece of text in quotes:** `"*foo bar*"` finds what `LIKE '%foo bar%'` finds. `"foo bar*"` and `"*foo bar"` leave one end open. Words in the middle stand whole, and a `*` anywhere else in quotes has no effect. One word, `"*foo*"`, is the same as `*foo*`. It differs from `LIKE` in these ways:
  - Signs, spaces and capitals do not count: `"*foo bar*"` also finds `Foo-Bar` and `foo, bar`.
  - It finds the other forms of the words too, as every search does: `"*id leave"` finds `paid leaving`, and `"*id leavin*"` finds `paid leave` once `leaving` is in the index. With `"language": "none"` it does not.
  - A single word that is cut at both ends needs two letters or more.
  - It can stand beside other parts, with `~3`, and in a field: `@title "*foo bar*" AND nurse`. Beside other parts, each cut end of a phrase of several words counts as one of the 32 parts; with two or three letters it counts as 4, and with one letter as 8.
- **One letter can be slow** in an index with very many different words, such as codes: about 150 ms for `1*` over 1.1 million codes in 10 million documents.
- Typos are counted in UTF-8 bytes, in words of up to 63 bytes.

## Accents

A word is the same with and without accents, in every language and every kind of search: `creme brulee`, `"crème brûlée"`, `cre*`, `*rul*` and `creme~1` all find `Crème brûlée`. There is nothing to set.

- **What is shown stays as written:** documents, snippets, completions and similar words have the accents of your documents. Texts can hold `é` as one character or as an `e` and an accent; completions and similar words always have it as one.
- **Letters without a plain form:** `ø` is read as `o`, `đ` as `d`, `ł` as `l`, `ı` as `i`, `ß` as `ss`, `æ` as `ae`, `œ` as `oe` and `þ` as `th`.
- **German:** with `"language": "german"`, `mueller` also finds `Müller`. This works for whole words, not for `muell*` or `*uell*`.
- **Hindi:** `हिन्दी` and `हिंदी`, `पाँच` and `पांच`, and `फ़िल्म` and `फिल्म` are the same, as whole words.
- **Persian:** a plural with a half-space (`کتاب‌ها`) is a form of its word, as without one. Between the words of a compound, a half-space counts as a space. A verb with one (`می‌روم`) is searched for without its `می` or `نمی`, except in a phrase.
- **Catalan:** `col·lecció` is one word, with or without the dot.
- **Ukrainian:** `об'єкт` is one word, with any apostrophe or none.
- **Serbian:** with `"language": "serbian"`, a word in Cyrillic letters and the same one in Latin letters find each other, as whole words.
- **Other scripts:** the accents of Greek, the vowel signs of Hebrew and Arabic and the stress marks of Russian do not count either, and `ё` is `е`. Marks that make another letter do count, such as those of `й`, `が` and the scripts of India.
- **An exact spelling does not come first.** A search for `José` finds `Jose` too, in the order of all results, and a phrase in quotes does the same. Words that differ only in an accent, such as `año` and `ano`, are found together.
- **Filters compare exactly:** `"José"` and `"Jose"` are two values.

## Checking the syntax

A search never fails on its signs, because people type all kinds of things: a sign that does nothing is passed over by itself, and the words are searched. `(paid leave`, `5" pipe` and `paid AND` search for their words. In excluded parentheses every word is left out, whatever signs stand there. A program or an agent that writes `@titel mug` or `mug AND` gets results that look right and are not. `strict_syntax: true` refuses such a search and says what is wrong:

```text
invalid search: `titel` at character 2: no field to search in has this name; did you mean `@title`?
```

- **Every sign and field has to do something.** So these are refused: fields that do not exist or have no word of their own (`@title -draft`, `@title *`), a comma without a field, `title:mug`, `AND`, `OR`, `|`, `NOT` or `-` without a word, quotes and parentheses without a partner or a word in them, a sign right behind a phrase or a parenthesis, signs in excluded parentheses, `word~3`, `*a*`, `*mug`, `*` beside words or another `*`, `"mug"~3`, a group of only exclusions beside a phrase or a part of a word (`"paid leave" (-draft)`), `*` in quotes anywhere but at the start of the first word or the end of the last, a typo in quotes (`"foo~1 bar"`; `"10~20 mg"` is a range and fine), and a text of only punctuation.
- **What is easy to misread is refused too:** an excluded word right after `OR` or before it, and one in a list with both `AND` and `OR`, as in `a OR b AND NOT c`, which leaves `c` out of all results. Put what belongs together in parentheses.
- **Where:** in every client and over HTTP, for searches as text. Over HTTP the answer is `400` with the code `invalid_query`. A search route does not take it, as people type there. A structured search has no syntax to check, and is refused with the option.

## Structured JSON

Structured JSON (`query.kind` is lowercase `"terms" | "phrase" | "prefix" | "infix" | "infix_terms" | "fuzzy" | "combined" | "match_all"`):

```json
{
  "query": { "kind": "phrase", "terms": ["registered", "nurse"], "highlight": true },
  "filter": { "shop": 7, "status": "active", "price": { "max": 20 } },
  "limit": 20
}
```

A phrase takes `slop` (words in between), and `open_start` and `open_end` for a first or last word that can be cut: `{ "kind": "phrase", "terms": ["mily", "leav"], "open_start": true, "open_end": true }`.

In `infix_terms`, needles of two or more UTF-8 bytes after case and accent folding match as substrings (so `"中"` stays 3 bytes and uses infix matching), while non-empty single-byte needles (such as `"a"` in `["a", "queen"]`, `"i"` and `"9"` in `["i", "9"]`, or `"é"` which folds to `"e"`) fall back to exact-stem word matching; empty needles match nothing.

### Phrases, words and patterns in one search

The kind `combined` has four lists of queries, of any kind and also of this one:

```json
{
  "query": {
    "kind": "combined",
    "all": [
      { "kind": "phrase", "terms": ["paid", "leave"] },
      {
        "kind": "combined",
        "any": [
          { "kind": "terms", "terms": ["california"], "field_mask": "title" },
          { "kind": "prefix", "prefix": "calif" }
        ]
      }
    ],
    "none": [{ "kind": "terms", "terms": ["draft"] }],
    "prefer": [{ "kind": "terms", "terms": ["nurse", "union"] }],
    "highlight": true
  }
}
```

- **`all`:** each must match.
- **`any`:** if there are any, one or more must match, also beside `all`.
- **`none`:** none may match. Words here find no synonyms, as in `exclude_terms`. With only `none`, every other document is found.
- **`prefer`:** raises the documents that match, and changes nothing else.
- **The score** is the sum of the scores of all parts that match. A prefix, a substring or a typo counts with its best matching word here, because one can stand for thousands of words. On its own it counts with their sum.
- **`highlight`** goes on the outermost `combined` and marks every part. `explain: true` adds `parts`: each part as text, whether the document has it, and what it added.
- **Typed text** can say the same: `"paid leave" AND (@title california OR @(title,heading,code,text) calif*) -draft`.
- `allow_typos` works for the plain words of every list but `none`. `suggest_spelling` suggests nothing for a `combined` query in JSON.

## Options

- `weights: { "name": 5, "description": 0 }` changes how much a match in these fields counts, for one search. Fields with the same word in `fields` share a weight. A match only in fields of weight 0 does not count. It is slower, as it reads the position of each word: a quoted phrase in 2.3 million of 10 million documents took 9 ms instead of 0.1.

## Counting values

`facets` names fields whose values are counted, for the list beside the results: which brands there are, and how many of each. A field must be a `filter`, `number` or `date` of [`fields`](fields.md).

```json
{
  "q": "mug",
  "filter": { "brand": "Acme" },
  "facets": [
    "brand",
    { "field": "price", "buckets": [10, 50] },
    { "field": "added", "every": "month" }
  ]
}
```

```json
{
  "facets": {
    "brand": {
      "values": [
        { "value": "Acme", "count": 12 },
        { "value": "Bolt", "count": 5 }
      ],
      "left_out": { "values": 0, "documents": 0 },
      "without_value": 1
    },
    "price": {
      "ranges": [
        { "to": 10, "count": 3 },
        { "from": 10, "to": 50, "count": 8 },
        { "from": 50, "count": 1 }
      ],
      "lowest": 4.5,
      "highest": 62
    }
  }
}
```

- **A name alone** lists the 10 most common values. `{ "field": "brand", "limit": 100 }` lists more, up to 1,000. `left_out` says what is not listed.
- **`buckets`** divides numbers or dates at these values. Each range goes from `from` up to but not including `to`.
- **`every`** counts dates by `hour`, `day`, `week`, `month`, `quarter` or `year`, and lists the periods that have documents.
- **`lowest` and `highest`** come with every number and date, for the ends of a slider.
- **A count ignores the filter on its own field.** With the filter above, `brand` still counts the other brands, so that a page can offer them. All other filters hold, that on the customer always.

## Sorting and pages

```json
{ "q": "mug", "sort": ["price", "-added", "id"], "limit": 20 }
```

- **`sort`** takes a `filter`, `number` or `date`, with `-` before the name for the largest or latest first. Documents without a value come last. Among equal ones the best match comes first, or the lowest ID when the list ends with `"id"`. Without `sort`, the best match comes first. Text IDs have an order that each index makes up for itself and keeps when it is rebuilt, so two indexes with the same data can order equal documents differently; to decide it yourself, sort by a field whose values all differ.
- **Pages:** `offset` skips hits, up to 10,000. To go on without that limit, and without a hit twice while others write, end `sort` with `"id"`. The answer then has `next`, such as `[12.5, "2026-03-01T00:00:00Z", 17]`: send it as `after` for the next page. Without `next` no page follows. After a page that is exactly full, `next` is there and the next page can be empty.
- **How many there are:** `total_hits` can be too low, because a search stops early. Ask with `need_exact_total: true`.

## Grouping results

`group_by` collapses matching documents that share a field value into one result per group—for example, collapsing multiple `#anchor` sections of the same documentation page by `page_url`, or deduplicating multi-tenant records by `account_id`.

```json
{
  "q": "install",
  "group_by": { "field": "page_url", "limit": 2 },
  "include_docs": true,
  "highlight": true
}
```

Pass either a field name shorthand (`"group_by": "page_url"`, which keeps 1 hit per group) or an object (`{ "field": "page_url", "limit": 2 }`, with `limit` from `1` to `10`, default `1`).

```json
{
  "hits": [
    {
      "id": 1,
      "score": 4.82,
      "snippet": "<mark>Install</mark> TalonSearch quickly...",
      "group_hits": [
        { "id": 2, "score": 3.15, "snippet": "Run the <mark>install</mark> container..." }
      ],
      "group_total": 3
    }
  ],
  "total_hits": 2
}
```

- **Allowed fields:** any `filter`, `number`, `date` or `customer` field in `fields`.
- **Ranking:** groups are ordered by their highest-ranked matching hit (respecting `sort` or relevance), and sub-hits inside `group_hits` follow the same order.
- **`group_hits` and `group_total`:** `group_total` gives the total number of matching documents in that group. `group_hits` holds the additional `1..=(limit - 1)` hits in the group and is omitted when `limit` is `1` or when no extra hits match. `include_docs`, `highlight`, and `explain` hydrate both the lead hit and every hit in `group_hits`.
- **Pagination and `total_hits`:** `total_hits` reports the exact count of distinct matching groups, and `offset`/`limit` paginate distinct groups. `group_by` cannot be combined with `after` cursors; use `offset` to paginate grouped results.
- **Missing values and arrays:** documents with a missing or `null` value in a `filter`, `number`, or `date` field each form their own singleton group so they are never collapsed together. For multi-valued array fields, the document's lowest value in sort order determines its group. A `customer` field groups by its numeric ID (`0` when omitted).
- **Several indexes & facets:** `group_by` works across `POST /search` / `searchIndexes` (collapsing groups across indexes, with `index` set on both lead hits and `group_hits`) and alongside `facets`. Over `GET /indexes/:name/search`, pass `group_by=<field>` and optional `group_limit=<1..10>`.
- **Candidate limit:** `group_by` bounds matched candidate documents to 250,000 per search to keep working memory predictable; add a `filter` or narrower query terms if a broad query exceeds it.

## Snippets and highlighted titles

`highlight: true` adds to each hit what a results page shows:

```json
{
  "id": 1,
  "score": 7.31,
  "highlighted_title": "<mark>Parental leave</mark>",
  "snippet": "...Ask your manager first. Paid <mark>parental leave</mark> is 12 weeks for every employee, and..."
}
```

- **`highlighted_title`** is always the whole title, so a page can show it as it is. Without a match it has no marks. It has this name also when your field is called `name`. A document without a title has none.
- **`snippet`** is the part of the text with the most different words of the search, and among those with the most matches. It starts and ends with whole words, and with the start of a sentence where one is near. `...` stands where text is left out. In Chinese, Japanese, Thai and other scripts without spaces, it can start and end at any character.
- **Without a match in the text,** the snippet is how the text begins. When only the `heading` or `code` matches, such as a section title or product number, the snippet is that field with its marks. A document without a text has no snippet otherwise.
- **What is marked:** every form of a word that the search finds, synonyms and [similar words](#allowing-typing-mistakes), and a phrase as one piece. A prefix, a part of a word or a typo marks every form of the words it stands for, so `leavin*` can mark `leave`. Marks stand only in fields that were searched: `@title leave` marks nothing in the text, and neither does a search that gives the text a weight of 0. Of `@title handbook AND @text california` each word is marked in its own field. A part of a word (`*ueen*`) marks the whole word, or only its letters in a script without spaces and in a word that is longer than the snippet.
- **`snippet_chars`** is the most characters of text in a snippet, from 24 to 4,096: 180 when left out. The marks and the dots come on top. The title is never cut.
- **`highlight_pre` and `highlight_post`** replace `<mark>` and `</mark>`. A title or snippet has at most 32 KiB of them, which ordinary marks never reach. What is found after that has no mark.
- **Both are safe to put into the HTML of a page.** `&`, `<`, `>`, `"` and `'` of the document are written as `&amp;`, `&lt;` and so on, and `snippet_chars` counts each as one. Only the marks are HTML.
- **`highlight_escape_html: false`** gives the text as it is, for a terminal or for a page that sets it as text. Do not put that into HTML.
- **`highlight_pre` and `highlight_post` are never escaped.** When your server passes on the options that a visitor sends, leave these three out or set them yourself. [`talonsearch/handler`](search-routes.md#marks-and-explanations) refuses them unless you allow them.
- `*` and an empty search have neither.

## Why a search found nothing

Add `explain: true`. When nothing is found, the response has `no_hits`:

```json
{
  "reason": "no document that the filter allows has `hiking` in name, sku, description",
  "documents": 412,
  "words": [
    { "word": "boots", "documents": 9 },
    { "word": "hiking", "documents": 0 }
  ],
  "fields": ["name", "sku", "description"],
  "not_searched": ["price", "tags"]
}
```

- **`documents`** is how many the filter allows. With `0`, the filter is the reason.
- **`words`** has the first 16 words or patterns, and how many of those documents have each. With excluded words in the search, `without_excluded` is how many it would find without them.
- **`not_searched`** names the fields that no search looks in, such as those to keep or to filter by.
- All counts are of documents that the filter allows, so a customer learns nothing about the documents of others.
- It costs a few searches more, only when nothing is found.

## Limits

One search can have up to `1,024` words or substrings, excluded words included. Its text can have up to 256 KiB (262,144 bytes), and up to `8,192` words and signs together. These limits also hold without `strict_syntax`. A phrase can have up to `256` words, and up to `64` substrings can be required together. A search of several parts, typed or as a `combined` query, can have up to `32` of them, `256` words in all its phrases together, and groups `8` deep. A phrase, a pattern, a substring or a list of words is one part. A larger search is refused with an error that names the limit: HTTP answers `400` with the code `invalid_query`. A highlight tag can have up to `1,024` bytes.

All patterns of a search together can stand for `2,000,000` words, and a word counts again in each segment of the index that has it. Beyond that the search is refused in the same way.

**A search is stopped after 2 seconds** with an error, and never with a part of its hits:

```text
the search was stopped, as it took longer than 2000 ms (`search_timeout_ms`); use rarer words, shorter phrases, fewer parts, or more letters before or after `*`
```

- **The limit protects the server; it is no exact clock.** A search ends at the latest 100 ms after it, and one that is done a little late still gives its answer. Reading files that are not in memory yet can take longer, and so can `explain` with a pattern that matches a single word of many megabytes.
- **Change it** for one search with `search_timeout_ms`, in every client and over HTTP. `0` sets no limit.
- **A server has its own limit,** `--search-timeout-ms` or `search_timeout_ms` in [`talonsearch.json`](config.md). A search can ask it for less, not for more, so give it a value that you can afford for every visitor. With `0` there it has none.
- **The whole request counts,** with facets, snippets, similar words, several indexes and all searches of an `msearch`. In the same process, each search of an `msearch` has its own time. For `searchIds` over HTTP it is the time to find the matches, not to send them: all IDs of 10 million documents are found in about 0.1 seconds. In the same process, where the answer comes whole, text IDs are read within that time too.
- **The code is `search_timeout`,** with the status `503` over HTTP. Clients do not send the search again.

**An answer of a server has at most 16 MiB** of documents, snippets, explanations and counts, for all searches of an `msearch` together. Beyond that the whole request gets `413` with the code `answer_too_large`. Ask for fewer hits, or leave out `include_docs` and read the documents that you show with `documents/get`. One document alone can have more, and [all matching IDs](#all-matching-ids-for-your-database) have no such limit. In your own process there is none either.

## Allowing typing mistakes

`allow_typos: true` also finds what someone probably meant: `atendance policy` finds documents with `attendance`, and `creditcard` those with `credit card`. It is off unless a search asks for it.

- **Which words:** those that no document has, or few: fewer than 30, or fewer than one in 3,000 where that is more. They need at least four letters, all of them from a to z once their accents are gone. Quoted phrases, excluded words, prefixes, substrings, `word~1` and words with synonyms only find what is typed, and so do words with digits and those of more than 256 bytes.
- **What such a word also finds:** up to five words that start with the same letter and are one typing mistake away, or two for words of seven letters or more. Each has to be in at least three times as many documents as the word as typed.
- **In a search for one word,** nothing else says what was meant, so less is allowed: in words of four letters only two letters that changed places or a letter typed once instead of twice, or the reverse, and two mistakes only in long words. For a word of up to five letters, similar ones also have to be in at least ten documents, or in one of 200 where that is less.
- **A space too many or too few:** `note book` also finds `notebook`, and `creditcard` finds `credit card` where at least ten documents have it. Only plain words do this, not those in parentheses, in one field or beside a phrase.
- **What was typed counts most.** In a search for one word, every document that has it comes before those with a similar one. In a longer search a similar word counts less, the more it differs. With a [`sort`](#sorting-and-pages) of your own, documents with similar words stand among the others, and `total_hits` counts them.
- **Show it on the page.** The response names the words: `"similar_words": [{ "word": "atendance", "similar": ["attendance"] }]`. `word` is as typed, in lower case, and `similar` has the nearest first, each as one of your documents writes it. Without any, there is no `similar_words`.
- **With a filter,** only words of documents that it allows are named and used, so customers who share an index never see a word that only others have. How rare the typed word is, is counted in all documents: one that is common among other customers finds nothing similar.
- **When not to use it:** where people search for product codes or an exact name, and expect nothing when it is not there.
- **Limits:** similar words are looked for only for the first ten rare words of a search.

## The form that was typed first

A search for `running` also finds `run` and `runs`, and normally they count the same. In an index with the setting [`typed_words_first`](fields.md#other-settings), documents with `running` count more.

- **In one search:** a search of such an index uses the setting unless it says `typed_words_first: false`. Then its order and scores are those of an index without the setting.
- **`true` needs the setting.** An index without it does not know which form a document has, so the search is refused. Make the index again with `"typed_words_first": true` in its schema.
- **With [`allow_typos`](#allowing-typing-mistakes):** each works with and without the other.
- **[All IDs](#all-matching-ids-for-your-database)** take it only with `include_scores: true`, because without scores they have no order.

## Did you mean

`suggest_spelling: true` says how it would be spelled right: "Did you mean". It is off unless a search asks for it.

- **The answer has `did_you_mean`:** the whole search as text with the misspelled words replaced, such as `"@title attendance policy -draft"` for `@title atendance policy -draft`. Everything else stays as typed. Search for it with the same filter and options when someone picks it. Without a suggestion there is no `did_you_mean`.
- **Which words:** those that no document in the index has, with at least six letters, all of them from a to z once their accents are gone. Words with digits, quoted phrases, excluded words, prefixes, substrings, `word~1` and words with synonyms stay as typed.
- **What it suggests:** a word one edit away, or two for words of eight letters or more, that starts with the same letter. Of several, the other words of the search choose: the one that shares more documents with them than chance would give. If none shares a document with them, the word stays as typed. For a word on its own it is the most common one. At most three words are replaced.
- **With a filter,** the suggestion too only has words of documents that the filter allows, spelled as there. A word that only another customer has is not taken for misspelled, so customers who share an index can sometimes tell that another one uses it.
- **Which one to use:** `allow_typos` helps people at once, and adds results that are sometimes wrong. A suggestion leaves the search and its results as they are, so it also fits where people search for names or product codes. A search can have both.
- **A structured search** gets its suggestion as text too: `{ "kind": "terms", "terms": ["atendance", "policy"], "field_mask": "title" }` gives `@title attendance policy`. It gets none when no text would stand for its words, such as one with a space in it.
- **Cost:** a search without the option costs the same as before, and one with nothing to suggest hardly more. With a misspelled word, looking for the right one adds to the search as typed: for searches of two and of four words 0.1 and 0.2 ms on 290,000 forum posts, 0.5 and 1.3 ms on 200,000 generated documents, and 22 and 59 ms on 10,000,000. For one customer among many it was 1.6 ms there.
- **How good it is:** in searches made from three collections of texts, each with one misspelled word, the right document was among the first ten for 84, 52 and 84 of 100 as typed, and for 97, 70 and 96 when the suggestion was followed.

## Completing words while someone types

`complete` turns what someone has typed so far into whole searches: `attendance pol` into `attendance policy`. Call it on every key press, and search for the one that is picked.

```ts
await products.complete("enamel mu", { limit: 5, filter: { account_id: 7 } }); // ["enamel mug"]
```

- **Everywhere:** `complete(q, { limit, filter })` in TypeScript, Python, PHP and Go, in process and over HTTP, returns a list of texts. `GET` and `POST /indexes/:name/complete` answer `{ "completions": ["attendance policy", ...] }`. In a route of `talonsearch/handler`, add `complete=true` to a search: `/api/search?q=attendance+pol&complete=true`. Your `authorize` applies to it.
- **Which words:** only the last word is completed, from two letters on, and the rest stays as typed. After a space there is nothing to complete. `limit` is 5 when left out, and 20 at most. A word that is typed in full is not in the list. Of the forms of a word, such as `policy` and `policies`, one is shown, because a search for either finds the same.
- **Accents:** `cre` and `crè` are both completed to `crème`. When documents have both `creme` and `crème`, `cre` gives the more common one, and `crè` the one with the accent.
- **Order:** first the words that most documents have, of those that the filter allows. The words before stay as typed and decide nothing, so a completion can find no document that has all of its words.
- **Filters:** a completion is always a word that stands, in that form, in a document that the filter allows. So nobody is shown a word that only another customer has.
- **Not completed:** a word that is looked for in one field only, after `@field`, and a word with `*` or `~` after it.
- **Cost:** in our speed test, 99 of 100 calls in process took less than 0.1 ms on 200,000 documents and less than 2 ms on 10,000,000, also those for the first two letters and those for one customer of many. The first call after opening an index took up to 5 ms on 10,000,000 documents. It takes longer when the files of the index have to come from the disk. Very long documents cost more, because the words are read from their texts: with reports of 70 KB each, 4 ms is usual and 9 ms possible.
- **What it leaves out:** a common word is counted in its first 256 documents, and the rest is estimated from those. In each segment it looks at 65,536 words that start with what was typed, in alphabetical order. Only codes and numbers have more, and one letter more is enough for them. The most common words of all segments together are found, also when a word is not among the first in any of them. The search for these ends after 512 words of each segment, or after segments have counted words of others 4,096 times, those first that can be in the most documents. So among very many words in few documents each, one that is a little more common can be missing.

## Searching several indexes

`searchIndexes` searches several indexes as if they were one, for example one index for each year or region. The query and the options are those of a search in one index:

```ts
const found = await client.searchIndexes(["tickets-2025", "tickets-2026"], "invoice", {
  limit: 10,
});
found.hits[0]; // { index: "tickets-2026", id: 7, score: 9.1 }
await client.completeIndexes(["tickets-2025", "tickets-2026"], "invo"); // ["invoice"]

// In process, each open index gets its name here:
TalonNativeIndex.searchIndexes({ "tickets-2025": last, "tickets-2026": current }, "invoice");
```

|                 | Over HTTP or a socket                              | In process                                                       |
| --------------- | -------------------------------------------------- | ---------------------------------------------------------------- |
| TypeScript, PHP | `client.searchIndexes`, `client.completeIndexes`   | `TalonNativeIndex.searchIndexes`, `.completeIndexes` (PHP: `::`) |
| Python          | `client.search_indexes`, `client.complete_indexes` | `TalonNativeIndex.search_indexes`, `.complete_indexes`           |
| Go              | `client.SearchIndexes`, `client.CompleteIndexes`   | `SearchIndexesNative`, `CompleteIndexesNative`                   |

A structured search can take the place of the text; in Go it goes to `client.SearchIndexesStructured` over HTTP or `SearchIndexesStructuredNative` in process. The server's route is `POST /search`, whose body is that of a search in one index, with the names in `indexes`:

```bash
curl http://127.0.0.1:7700/search \
  -d '{ "indexes": ["tickets-2025", "tickets-2026"], "q": "invoice", "limit": 10 }'
# {"hits":[{"index":"tickets-2026","id":7,"score":9.1}, ...],"total_hits":31}
```

- **What it finds:** what one index with all these documents finds: the same hits, counts and facets. How rare a word is, which words a prefix or typo stands for, similar words and a "Did you mean" are decided by all of them together. All options work.
- **Order:** scores can be compared across the indexes. How long a text is for its kind is measured within each index, or within each part of one, so two results with nearly the same score can change places against one index.
- **IDs:** each hit says its `index` (Go: `Index`). An ID that two of the indexes have is two documents, and both are found.
- **Which indexes:** 1 to `64`, each by its full name. They need the same settings. Only [`typed_words_first`](#the-form-that-was-typed-first) can differ, and then a search has to say `typed_words_first: false`, because scores with it do not compare with scores without it. When one is missing, still being filled or has other settings, the whole search is refused, and the error names it.
- **Customers:** a filter applies in every index. The caller chooses the indexes, so do not take their names from a visitor, and do not let a visitor's browser reach these two routes. A proxy's rules for `/indexes/...` do not apply to them. `talonsearch/handler` always searches the one index that it was given.
- **Completing words:** `completeIndexes`, or `POST /complete` with `indexes` and `q`, does the same for [completions](#completing-words-while-someone-types).
- **Not possible:** several such searches in one `msearch`.
- **Cost:** about that of one index with as many segments. The words are counted in all indexes first, which took 0.001 to 0.04 ms with 1,000,000 documents in up to 16 indexes. It takes longer for a prefix or part that stands for tens of thousands of words: 10 ms for `a*` in 400,000 documents of random words.

## All matching IDs, for your database

A search returns up to 1,000 hits, and pages end after 11,000. `searchIds` returns the IDs of all matching documents in one call, so that your database can filter by its own columns, sort and page:

```ts
const { ids } = await products.searchIds("enamel mug", { filter: { account_id: 7 } });
const page = await sql`
  SELECT * FROM products
  WHERE id = ANY(${sql.array([...ids], "BIGINT")}) AND stock > 0
  ORDER BY price LIMIT 20`;
```

- **Everywhere:** `searchIds` in TypeScript and PHP, `search_ids` in Python and `SearchIDs` in Go, in process and over HTTP at [`/indexes/:name/ids`](http-api.md#all-matching-ids). `talonsearch ids <index> <query>` prints one ID on each line. It fails on a text ID with a line break; the JSON of the server has those too. In TypeScript, PHP and Python a structured search can take the place of the text; in Go it goes in `Structured`.
- **One index at a time.** For [several indexes](#searching-several-indexes) call it once for each, as their IDs are of different tables.
- **The same documents** as a search finds with the same text and options, all from one state of the index, also while others write.
- **Options:** `filter`, `exclude_terms`, `weights`, `allow_typos`, `strict_syntax`, `default_operator`, `prefix_last_term`, `include_private`, `include_scores`, `typed_words_first` (with `include_scores`), `search_timeout_ms` and `limit`. Any other option of a search is refused, because it would change nothing.
- **All of them, unless you set a `limit`.** With `include_scores: true`, a search that matches more than 1,000,000 documents needs one. `total_hits` always says how many documents match, so with fewer `ids` than that you do not have all. An answer that breaks off on the way is an error.
- **Not ranked.** Numbers come in rising order, which databases look up fastest. Text IDs come in no order that means anything. For the best matches first, set `include_scores: true`: the answer then has a `scores` list beside `ids`, in the same order.
- **What you get:** a `Float64Array` in TypeScript, an `array` in Python, a list of `int` in PHP and `[]uint64` in Go. Text IDs are lists of texts.
- **In the database,** pass them as one value, not as a long `IN (...)`: `id = ANY($1)` in PostgreSQL, `id IN (SELECT value FROM json_each(?))` in SQLite.
- **Memory:** your program holds 8 bytes for each number, and more for PHP and for texts. The server holds one bit for each document of the index and sends the IDs in pieces.
- **Strangers:** `talonsearch/handler` does not offer this call. Make a route of your own if your visitors need it, and set a `limit`.

## Finding related documents

For a "related articles" list, search for the words that a document uses most, without the common words of its language:

```ts
const COMMON = new Set(
  "a about after all also an and any are as at be because been before but by can could did do does for from had has have he her here him his how if in into is it its just like many may me more most my new no not now of on one only or other our out over said she should so some such than that the their them then there these they this those through to under up use used using very was we were what when where which who why will with would you your".split(
    " ",
  ),
);

function related(id: number, filter: { shop?: number } = {}) {
  const doc = index.getDoc(id);
  if (!doc || (filter.shop !== undefined && doc.shop !== filter.shop)) {
    return [];
  }
  const counts = new Map<string, number>();
  // The words of the title count three times.
  const text = `${`${doc.title ?? ""} `.repeat(3)}${doc.body ?? ""}`.toLowerCase();
  for (const word of text.split(/[^\p{L}\p{N}]+/u)) {
    if (word.length > 2 && !COMMON.has(word)) {
      counts.set(word, (counts.get(word) ?? 0) + 1);
    }
  }
  const terms = [...counts].sort((a, b) => b[1] - a[1]).slice(0, 25);
  if (terms.length === 0) {
    return [];
  }
  const { hits } = index.searchStructured({
    query: { kind: "terms", terms: terms.map(([word]) => word), require_all: false },
    filter,
    limit: 6,
  });
  // The document itself is usually the first.
  return hits.filter((hit) => hit.id !== id).slice(0, 5);
}
```

If customers share the index, always pass the customer, as in every search. The function also returns nothing for a document of another customer.
