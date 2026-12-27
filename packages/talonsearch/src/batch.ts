import { checkSyncOptions, isEngineFilter, isPlainObject } from "./options.ts";
import type { AnyDoc, DocId, IndexSchema, SyncOptions } from "./types.ts";

export const MAX_BATCH_DOCS = 20_000;
/** UTF-8 can take three bytes per UTF-16 unit, so this stays under the server's 64 MiB limit. */
const MAX_BATCH_CHARS = 16 * 1024 * 1024;

/** Splits documents into JSON array strings small enough for one request. */
export function takeBatches(): {
  add(doc: unknown): string | undefined;
  rest(): string | undefined;
} {
  let parts: string[] = [];
  let chars = 0;
  const flush = (): string => {
    const out = `[${parts.join(",")}]`;
    parts = [];
    chars = 0;
    return out;
  };
  return {
    add(doc) {
      const json = JSON.stringify(doc);
      const full = parts.length > 0 && chars + json.length > MAX_BATCH_CHARS ? flush() : undefined;
      parts.push(json);
      chars += json.length + 1;
      return full ?? (parts.length >= MAX_BATCH_DOCS ? flush() : undefined);
    },
    rest: () => (parts.length > 0 ? flush() : undefined),
  };
}

/** About how long the text of a document is. Quotes and control characters inside its texts add to it. */
function charsOf(doc: object): number {
  let chars = 0;
  // Faster than `Object.entries`, which makes a list for each document.
  for (const key in doc) {
    const v = (doc as AnyDoc)[key];
    if (typeof v === "string") {
      chars += v.length;
    } else if (typeof v === "object" && v !== null) {
      chars += String(JSON.stringify(v)).length;
    }
    chars += 16;
  }
  return chars;
}

/**
 * The same for an array, which can be made into text many documents at a time. That takes less time
 * than one by one, and the server waits less. Not for other iterables: they may hand out one object
 * again and again.
 */
export function* arrayBatches(
  docs: readonly object[],
  check: (doc: object) => void,
): Generator<string> {
  let most = MAX_BATCH_DOCS;
  for (let at = 0; at < docs.length;) {
    let end = at;
    for (let chars = 0; end < docs.length && end - at < most; end++) {
      const doc = docs[end]!;
      check(doc);
      chars += charsOf(doc);
      if (chars > MAX_BATCH_CHARS && end > at) {
        break;
      }
    }
    const json = JSON.stringify(docs.slice(at, end));
    if (json.length > MAX_BATCH_CHARS && end - at > 1) {
      most = (end - at) >> 1;
      continue;
    }
    yield json;
    at = end;
    most = MAX_BATCH_DOCS;
  }
}

/**
 * `true` when a filter value, or anything inside it, has no value once it is JSON: that drops
 * undefined, functions and symbols, and writes null for NaN and the infinities.
 */
export function lacksValue(v: unknown): boolean {
  // JSON refuses a bigint by itself.
  if (typeof v === "string" || typeof v === "boolean" || typeof v === "bigint") {
    return false;
  }
  if (typeof v === "number") {
    return !Number.isFinite(v);
  }
  if (Array.isArray(v)) {
    return v.some(lacksValue);
  }
  if (v instanceof Date) {
    return Number.isNaN(v.getTime());
  }
  const inner = isPlainObject(v) ? Object.values(v) : [];
  return inner.length === 0 || inner.some(lacksValue);
}

const ENGINE_TENANT = ["tenant_id", "tenant_ids"];

/** The filter keys that say which tenant to search. */
export function tenantFilters(schema: IndexSchema | undefined): string[] {
  const own = schema?.fields?.tenant_id;
  return own === undefined || isEngineFilter(own) ? ENGINE_TENANT : [...ENGINE_TENANT, own];
}

export function missingTenant(key: string): string {
  return `filter \`${key}\` has no value; leave the key out to cover every tenant`;
}

function isBlank(v: unknown): boolean {
  if (typeof v === "string") {
    return v.trim() === "";
  }
  return Array.isArray(v) ? v.some(isBlank) : lacksValue(v);
}

/** Refuses a filter that names the tenant without a value, which would search every tenant. */
export function checkTenant(filter: object | null | undefined, keys = ENGINE_TENANT): void {
  if (!filter) {
    return;
  }
  for (const key of keys) {
    if (Object.hasOwn(filter, key) && isBlank((filter as AnyDoc)[key])) {
      throw new TypeError(missingTenant(key));
    }
  }
}

/**
 * The body of a search over HTTP. JSON drops a filter that is undefined, and this client does not
 * know which of your names is the tenant. So the server gets the names that were dropped.
 */
export function searchBody<T extends { filter?: object | null }>(
  request: T,
): T & { unset_filters?: string[] } {
  const filter = request.filter;
  checkTenant(filter);
  const unset = Object.entries(filter ?? {})
    .filter(
      ([key, v]) => !isEngineFilter(key) && (JSON.stringify(v) as string | undefined) === undefined,
    )
    .map(([key]) => key);
  return unset.length > 0 ? { ...request, unset_filters: unset } : request;
}

/**
 * The filter of a sync. JSON drops undefined fields, so a missing tenant would widen the sync to
 * every tenant and delete their documents.
 */
export function syncFilter(opts: SyncOptions): object {
  checkSyncOptions(opts);
  if (!("filter" in opts)) {
    return {};
  }
  const filter: unknown = opts.filter;
  const [key] = Object.entries(filter ?? {}).find(([, v]) => lacksValue(v)) ?? [];
  if (key !== undefined && isPlainObject(filter)) {
    throw new TypeError(
      `sync: filter \`${key}\` has no value; leave the key out to cover every value of it`,
    );
  }
  if (typeof filter !== "object" || lacksValue(filter)) {
    throw new TypeError("sync: `filter` has no value; leave it out to cover the whole index");
  }
  return filter as object;
}

/** Rejects numbers JavaScript cannot hold exactly; string IDs pass through. */
export function assertDocId(id: unknown): asserts id is DocId {
  if (typeof id === "string" || id === undefined) {
    return;
  }
  if (!Number.isSafeInteger(id) || (id as number) < 0) {
    throw new RangeError(
      `document id ${String(id)} must be a non-negative safe integer (<= ${Number.MAX_SAFE_INTEGER}) or a string`,
    );
  }
}
