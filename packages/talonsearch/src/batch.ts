import { checkSyncOptions, isPlainObject } from "./options.ts";
import type { AnyDoc, DocId, FieldList } from "./types.ts";

export const MAX_BATCH_DOCS = 20_000;
/** UTF-8 can take three bytes per UTF-16 unit, so this stays under the server's 64 MiB limit. */
const MAX_BATCH_CHARS = 16 * 1024 * 1024;

/** Splits documents into JSON array strings small enough for one request. */
function takeBatches(): {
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
function* arrayBatches(
  docs: readonly object[],
  check: ((doc: object) => void) | undefined,
): Generator<string> {
  let most = MAX_BATCH_DOCS;
  for (let at = 0; at < docs.length;) {
    let end = at;
    for (let chars = 0; end < docs.length && end - at < most; end++) {
      const doc = docs[end]!;
      check?.(doc);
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
 * Sends one batch after the other. While the engine works on one, the text of the next is made, which is
 * sent only if the one before it succeeded.
 */
export async function sendBatches(
  docs: object,
  send: (batch: string) => Promise<unknown>,
  check?: (doc: object) => void,
): Promise<void> {
  const reading = { stopped: false };
  const batches = jsonBatches(docs, check, reading);
  try {
    let next = batches.next();
    for (;;) {
      const batch = await next;
      if (batch.done) {
        return;
      }
      const sent = send(batch.value);
      next = batches.next();
      // Thrown above, once what came before it is written.
      next.catch(() => {});
      await sent;
    }
  } finally {
    // When a request failed, the source is read no further and is closed before the caller hears of it.
    reading.stopped = true;
    await batches.return(undefined).catch(() => {});
  }
}

async function* jsonBatches(
  docs: object,
  check: ((doc: object) => void) | undefined,
  reading: { stopped: boolean },
): AsyncGenerator<string> {
  if (Array.isArray(docs)) {
    yield* arrayBatches(docs as object[], check);
    return;
  }
  const batches = takeBatches();
  const isIterable = Symbol.iterator in docs || Symbol.asyncIterator in docs;
  const source = (isIterable ? docs : [docs]) as Iterable<object> | AsyncIterable<object>;
  for await (const doc of source) {
    if (reading.stopped) {
      return;
    }
    check?.(doc);
    const full = batches.add(doc);
    if (full !== undefined) {
      yield full;
    }
  }
  const rest = batches.rest();
  if (rest !== undefined) {
    yield rest;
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
  if (!isPlainObject(v) || Object.getOwnPropertyNames(v).length !== Object.keys(v).length) {
    return true;
  }
  const inner = Object.values(v);
  return inner.length === 0 || inner.some(lacksValue);
}

/** The field with one of these words. */
export function fieldWith(fields: FieldList, ...words: string[]): string | undefined {
  const has = (is: string) => is.split(" ").some((word) => words.includes(word));
  return Object.entries(fields).find(([, f]) => has(typeof f === "string" ? f : f.is))?.[0];
}

export const noFilterValue = (name: string): string => `filter \`${name}\` has no value`;

/**
 * A filter as JSON, and the names that JSON left out. Each value becomes JSON once, and under its name, which a
 * `toJSON` is told.
 */
export function filterJson(entries: [string, unknown][]): { json: string; unset: string[] } {
  const parts: string[] = [];
  const unset: string[] = [];
  for (const [name, value] of entries) {
    if (typeof value === "function" || typeof value === "symbol") {
      throw new TypeError(noFilterValue(name));
    }
    if (Array.isArray(value) && value.some(lacksValue)) {
      throw new TypeError(noFilterValue(name));
    }
    if (typeof value === "object" && value !== null && !Array.isArray(value) && lacksValue(value)) {
      throw new TypeError(noFilterValue(name));
    }
    const one = JSON.stringify({ [name]: value });
    if (typeof value === "object" && value !== null && JSON.stringify(JSON.parse(one)) !== one) {
      throw new TypeError(noFilterValue(name));
    }
    if (one === "{}") {
      unset.push(name);
    } else {
      parts.push(one.slice(1, -1));
    }
  }
  return { json: `{${parts.join(",")}}`, unset };
}

/**
 * A search as JSON has it. That drops a filter that is undefined, and only the index knows which of your
 * names is the customer. So it gets the names that were dropped, and refuses that one. Client-side
 * `signal` is stripped before serializing to the engine.
 */
export function searchBody<T extends { filter?: object | null; signal?: unknown }>(
  request: T,
): Omit<T, "signal"> & { unset_filters?: string[] } {
  const { signal, ...rest } = request;
  if (!rest.filter) {
    return rest;
  }
  const { json, unset } = filterJson(Object.entries(rest.filter));
  const read = { ...rest, filter: JSON.parse(json) as object };
  return unset.length > 0 ? { ...read, unset_filters: unset } : read;
}

/**
 * The filter of a sync. JSON drops undefined fields, so a missing customer would widen the sync to
 * every customer and delete their documents.
 */
export function syncFilter(opts: object): object {
  checkSyncOptions(opts);
  if (!("filter" in opts)) {
    return {};
  }
  const filter: unknown = opts.filter;
  const [key] = Object.entries(filter ?? {}).find(([, v]) => lacksValue(v)) ?? [];
  if (key !== undefined && isPlainObject(filter)) {
    throw new TypeError(
      `sync: ${noFilterValue(key)}; leave the key out to cover every value of it`,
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
