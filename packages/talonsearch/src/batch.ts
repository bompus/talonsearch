import { checkSyncOptions, isPlainObject } from "./options.ts";
import type { DocId, SyncOptions } from "./types.ts";

const MAX_BATCH_DOCS = 20_000;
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
  const inner = isPlainObject(v) ? Object.values(v) : [];
  return inner.length === 0 || inner.some(lacksValue);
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
  if (typeof filter !== "object" || lacksValue(filter)) {
    throw new TypeError(
      "sync: `filter`, or a field in it, has no value; leave `filter` out to cover the whole index",
    );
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
