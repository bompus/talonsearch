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

/** Rejects numbers JavaScript cannot hold exactly; string IDs pass through. */
/**
 * The filter of a sync. JSON drops undefined fields, so a missing tenant would widen the sync to
 * every tenant and delete their documents.
 */
export function syncFilter(opts: SyncOptions): object {
  if (!Object.hasOwn(opts, "filter")) {
    return {};
  }
  const filter: unknown = opts.filter;
  if (!filter || typeof filter !== "object") {
    throw new TypeError("sync: `filter` has no value; leave it out to cover the whole index");
  }
  const names = Object.keys(filter);
  const missing = names.find((k) => (filter as Record<string, unknown>)[k] == null);
  if (missing !== undefined || names.length === 0) {
    throw new TypeError(
      missing === undefined
        ? "sync: `filter` is empty; leave it out to cover the whole index"
        : `sync: filter \`${missing}\` has no value`,
    );
  }
  return filter;
}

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
