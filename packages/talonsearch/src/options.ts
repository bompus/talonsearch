import type { TalonHandlerOptions } from "./handler.ts";
import type { HttpClientOptions } from "./http.ts";
import type {
  AnyDoc,
  CompleteOptions,
  IdsOptions,
  IndexSchema,
  SearchRequest,
  SimpleSearchOptions,
  SyncOptions,
} from "./types.ts";

type Names = Record<string, true | undefined>;

/** The option names of `T`, which the compiler keeps complete. No prototype, so `toString` is not one. */
function namesOf<T>(names: Record<keyof T, true>): Names {
  return Object.assign(Object.create(null), names) as Names;
}

const SCHEMA = namesOf<IndexSchema>({
  fields: true,
  language: true,
  synonyms: true,
  typed_words_first: true,
  require_customer_filter: true,
});
const SYNC = namesOf<SyncOptions>({ filter: true, allowEmpty: true });
const HANDLER = namesOf<TalonHandlerOptions>({
  authorize: true,
  maxLimit: true,
  defaultLimit: true,
  filterFields: true,
  facetFields: true,
  sortFields: true,
  maxBodyBytes: true,
  corsOrigin: true,
  allowIncludeDocs: true,
});
const CLIENT = namesOf<HttpClientOptions>({
  baseUrl: true,
  unix: true,
  headers: true,
  timeoutMs: true,
  fetch: true,
});
const SHARED = {
  highlight: true,
  limit: true,
  offset: true,
  filter: true,
  exclude_terms: true,
  weights: true,
  need_exact_total: true,
  facets: true,
  sort: true,
  after: true,
  enable_proximity_boost: true,
  include_docs: true,
  highlight_pre: true,
  highlight_post: true,
  highlight_escape_html: true,
  snippet_chars: true,
  explain: true,
  profile: true,
  allow_typos: true,
  typed_words_first: true,
  suggest_spelling: true,
  include_private: true,
  search_timeout_ms: true,
  signal: true,
} as const;
const SEARCH = namesOf<SimpleSearchOptions>({
  ...SHARED,
  strict_syntax: true,
  default_operator: true,
  prefix_last_term: true,
});
const COMPLETE = namesOf<CompleteOptions>({
  limit: true,
  filter: true,
  include_private: true,
  search_timeout_ms: true,
  signal: true,
});
const IDS = namesOf<IdsOptions>({
  filter: true,
  exclude_terms: true,
  weights: true,
  allow_typos: true,
  strict_syntax: true,
  default_operator: true,
  prefix_last_term: true,
  include_private: true,
  include_scores: true,
  typed_words_first: true,
  limit: true,
  search_timeout_ms: true,
  signal: true,
});
const REQUEST = namesOf<SearchRequest & SimpleSearchOptions & { q: string }>({
  q: true,
  query: true,
  ...SHARED,
  strict_syntax: true,
  default_operator: true,
  prefix_last_term: true,
});
const MSEARCH = namesOf<{ signal?: AbortSignal }>({ signal: true });
const MULTI_INDEX_REQUEST = namesOf<
  SearchRequest & SimpleSearchOptions & { q: string; index: string }
>({
  index: true,
  q: true,
  query: true,
  ...SHARED,
  strict_syntax: true,
  default_operator: true,
  prefix_last_term: true,
});

/** Refuses an option that `names` does not have, and an object whose members a loop or JSON can miss. */
function check(
  call: string,
  given: object | undefined,
  names: Names,
  elsewhere?: (key: string) => string | undefined,
): void {
  if (given === undefined) {
    return;
  }
  checkPlain(call, given);
  for (const key in given) {
    if (names[key] === undefined) {
      const place = elsewhere?.(key);
      const known = Object.keys(names);
      const near = closest(key, known);
      const where = names["filter"] ? "; a field to filter by goes into `filter`" : "";
      const hint =
        place ??
        (near ? `did you mean \`${near}\`?` : `the options are ${known.join(", ")}${where}`);
      throw new TypeError(`${call}: unknown option \`${key}\`; ${hint}`);
    }
  }
}

/**
 * A misspelled getter of a class would go unnoticed, and JSON leaves out also the right ones. Nor does a loop,
 * a spread or JSON see a member that is not enumerable: a customer lost that way widens a search or a sync.
 */
function checkPlain(call: string, given: unknown, what = "the options"): void {
  if (
    !isPlainObject(given) ||
    Object.getOwnPropertyNames(given).length !== Object.keys(given).length
  ) {
    throw new TypeError(
      `${call}: ${what} must be a plain object, such as { ... }, with enumerable members`,
    );
  }
}

/**
 * Recursively verifies that a filter and every nested object inside it (operator objects or
 * `any`/`all` branches) is a plain object with only enumerable own members so `JSON.stringify`
 * cannot silently drop a customer constraint.
 */
export function checkFilterPlain(call: string, given: unknown, what = "`filter`"): void {
  checkPlain(call, given, what);
  for (const val of Object.values(given as Record<string, unknown>)) {
    if (Array.isArray(val)) {
      for (const item of val) {
        if (typeof item === "object" && item !== null && !(item instanceof Date)) {
          checkFilterPlain(call, item, what);
        }
      }
    } else if (typeof val === "object" && val !== null && !(val instanceof Date)) {
      checkFilterPlain(call, val, what);
    }
  }
}

function checkFilter(call: string, given: object | undefined): void {
  const filter: unknown = given && "filter" in given ? given.filter : undefined;
  if (filter !== undefined && filter !== null) {
    checkFilterPlain(call, filter, "`filter`");
  }
}

function isAbortSignal(value: unknown): value is AbortSignal {
  if (value instanceof AbortSignal) {
    return true;
  }
  if (typeof value !== "object" || value === null) {
    return false;
  }
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate["aborted"] === "boolean" &&
    typeof candidate["addEventListener"] === "function" &&
    typeof candidate["removeEventListener"] === "function"
  );
}

function checkSignal(call: string, given: object | undefined): void {
  const signal: unknown = given && "signal" in given ? given.signal : undefined;
  if (signal !== undefined && signal !== null && !isAbortSignal(signal)) {
    throw new TypeError(`${call}: \`signal\` must be an AbortSignal`);
  }
}

/** The options of a method that opens or maintains an index. `names` are those it takes. */
export function checkIndexOptions(call: string, given: object | undefined, names: string[]): void {
  const takes: Names = Object.assign(
    Object.create(null),
    Object.fromEntries(names.map((n) => [n, true])),
  );
  check(call, given, takes, (key) =>
    takes["schema"] && SCHEMA[key] ? `write it as { schema: { ${key}: ... } }` : undefined,
  );
  if (given && "schema" in given && given.schema) {
    checkPlain(call, given.schema, "`schema`");
  }
}

export function checkSyncOptions(given: object): void {
  check("sync", given, SYNC);
  checkFilter("sync", given);
}

/** Anything else, such as `false`, a Map or another library's `Response`, can have parts that no loop
 * over its fields shows. */
export function isPlainObject(value: unknown): value is AnyDoc {
  if (typeof value !== "object" || value === null) {
    return false;
  }
  const proto = Object.getPrototypeOf(value) as object | null;
  // `Object.prototype` differs between realms, but it is always the end of the chain and has this.
  return (
    proto === Object.prototype ||
    proto === null ||
    (Object.getPrototypeOf(proto) === null && Object.hasOwn(proto, "isPrototypeOf"))
  );
}

/** A handler without its `authorize` answers everyone, so one that cannot be called is refused. */
export function checkHandlerOptions(given: TalonHandlerOptions): void {
  check("createTalonHandler", given, HANDLER);
  if ("authorize" in given && typeof given.authorize !== "function") {
    throw new TypeError(
      "createTalonHandler: `authorize` must be a function; leave it out to answer everyone",
    );
  }
}

export function checkClientOptions(given: object): void {
  check("TalonHttpClient", given, CLIENT);
}

export function checkSearchOptions(given: object | undefined): void {
  check("search", given, SEARCH);
  checkFilter("search", given);
  checkSignal("search", given);
}

export function checkCompleteOptions(given: object | undefined): void {
  check("complete", given, COMPLETE);
  checkFilter("complete", given);
  checkSignal("complete", given);
}

export function checkIdsOptions(given: { limit?: number } | undefined): void {
  check("searchIds", given, IDS);
  const limit = given?.limit;
  if (limit !== undefined && (!Number.isSafeInteger(limit) || limit < 0)) {
    // JSON makes null of NaN, and that means no limit.
    throw new RangeError(
      `searchIds: \`limit\` must be a whole number, not ${String(limit)}; leave it out for all IDs`,
    );
  }
  checkFilter("searchIds", given);
  checkSignal("searchIds", given);
}

/** A whole search request, which takes every option beside either kind of query. */
export function checkRequest(given: object): void {
  check("search", given, REQUEST);
  checkFilter("search", given);
  checkSignal("search", given);
}

/** Options passed alongside a batch of requests in `msearch(requests, opts)`. */
export function checkMsearchOptions(given: object | undefined): void {
  check("msearch", given, MSEARCH);
  checkSignal("msearch", given);
}

/** A whole search request targeting its own index in a heterogeneous `POST /msearch` batch. */
export function checkIndexRequest(given: object): void {
  check("msearchIndexes", given, MULTI_INDEX_REQUEST);
  const index: unknown = "index" in given ? (given as { index?: unknown }).index : undefined;
  if (typeof index !== "string" || index.length === 0) {
    throw new TypeError("msearchIndexes: each request requires a non-empty string `index`");
  }
  checkFilter("msearchIndexes", given);
}

/** Longer names get no hint, as anyone who can reach a search route may send one. */
const MAX_HINTED = 64;

/** The known name that means the same as `key`, contains it, is contained in it, or is at most two
 * letters away. */
export function closest(key: string, known: string[]): string | undefined {
  if (key.length > MAX_HINTED) {
    return undefined;
  }
  const same = key === "query" ? "q" : key === "snippets" ? "highlight" : key;
  if (known.includes(same)) {
    return same;
  }
  const plain = (s: string): string => s.replace(/[_-]/g, "").toLowerCase();
  const k = plain(key);
  let best: string | undefined;
  let bestDistance = 3;
  for (const name of known) {
    const n = plain(name);
    const part = Math.min(k.length, n.length) >= 4 && (n.includes(k) || k.includes(n));
    // The distance is at least the difference in length.
    if (!part && Math.abs(k.length - n.length) >= bestDistance) {
      continue;
    }
    const distance = n === k ? 0 : part ? 1 : editDistance(k, n);
    if (distance < bestDistance && distance < k.length) {
      best = name;
      bestDistance = distance;
    }
  }
  return best;
}

function editDistance(a: string, b: string): number {
  let row = Array.from({ length: b.length + 1 }, (_, i) => i);
  for (let i = 1; i <= a.length; i++) {
    const next = [i];
    for (let j = 1; j <= b.length; j++) {
      const swap = (row[j - 1] ?? 0) + (a[i - 1] === b[j - 1] ? 0 : 1);
      next.push(Math.min(swap, (row[j] ?? 0) + 1, (next[j - 1] ?? 0) + 1));
    }
    row = next;
  }
  return row[b.length] ?? 0;
}
