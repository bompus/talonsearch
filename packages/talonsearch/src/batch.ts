import { checkPlain, checkSyncOptions, isPlainObject } from "./options.ts";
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
 * `true` when a parsed filter value, or anything inside it, has no value once it is JSON: that
 * drops undefined, functions and symbols, and writes null for NaN and the infinities.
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

const MAX_CAPTURE_DEPTH = 64;

const isRawJson = (v: object): boolean => {
  const fn = (JSON as { isRawJSON?: (x: unknown) => boolean }).isRawJSON;
  return typeof fn === "function" && fn(v);
};

const isBoxedPrimitive = (v: object): v is { valueOf(): number | string | boolean } =>
  v instanceof Number || v instanceof String || v instanceof Boolean;

type CapturedValue = { kind: "value"; value: unknown } | { kind: "unset" };

/** Reads each own enumerable property of `opts` once into a plain snapshot so getters never double-read. */
export function snapshotOptions(opts: object | undefined): Record<string, unknown> {
  const out = Object.create(null) as Record<string, unknown>;
  if (!opts) {
    return out;
  }
  for (const key of Object.keys(opts)) {
    out[key] = (opts as Record<string, unknown>)[key];
  }
  return out;
}

function captureSearchValue(
  val: unknown,
  key: string,
  fieldName: string,
  depth: number,
  call: string,
  allowToJson: boolean,
  isBranchObject: boolean,
  insideBranch: boolean,
  allowUndefinedOmit: boolean,
): CapturedValue {
  if (depth > MAX_CAPTURE_DEPTH) {
    throw new TypeError(`${call}: \`filter\` is too deeply nested`);
  }
  if (typeof val === "function" || typeof val === "symbol") {
    throw new TypeError(noFilterValue(fieldName));
  }
  if (val === undefined) {
    if (allowUndefinedOmit) {
      return { kind: "unset" };
    }
    throw new TypeError(noFilterValue(fieldName));
  }
  if (
    val === null ||
    typeof val === "string" ||
    typeof val === "boolean" ||
    typeof val === "number" ||
    typeof val === "bigint"
  ) {
    return { kind: "value", value: val };
  }
  if (typeof val === "object") {
    if (isRawJson(val)) {
      const one = JSON.stringify({ [key]: val });
      if (JSON.stringify(JSON.parse(one)) !== one) {
        throw new TypeError(noFilterValue(fieldName));
      }
      return { kind: "value", value: (JSON.parse(one) as Record<string, unknown>)[key] };
    }
    if (allowToJson) {
      // Read `toJSON` once into a local BEFORE checking Array/Date so array/Date serializers are
      // honored and getter-backed serializers are never invoked twice.
      const toJson: unknown = (val as { toJSON?: unknown }).toJSON;
      if (typeof toJson === "function") {
        const plain = isPlainObject(val);
        if (plain) {
          checkPlain(call, val, "`filter`");
          if (Object.keys(val).length !== 1) {
            throw new TypeError(noFilterValue(fieldName));
          }
        }
        const serialized: unknown = (toJson as (k: string) => unknown).call(val, key);
        if (!plain && typeof serialized === "object" && serialized !== null) {
          if (!(Array.isArray(val) && Array.isArray(serialized))) {
            checkPlain(call, val, "`filter`");
          }
        }
        return captureSearchValue(
          serialized,
          key,
          fieldName,
          depth,
          call,
          false,
          isBranchObject,
          insideBranch,
          allowUndefinedOmit,
        );
      }
    }
    if (Array.isArray(val)) {
      const arr: unknown[] = new Array(val.length);
      for (let i = 0; i < val.length; i++) {
        // Object elements inside an array are combinator branches (`any`/`all`), so undefined
        // anywhere inside them (including nested range/operator bounds) must never be omitted.
        const captured = captureSearchValue(
          val[i],
          String(i),
          fieldName,
          depth + 1,
          call,
          true,
          true,
          true,
          false,
        );
        if (captured.kind === "unset") {
          throw new TypeError(noFilterValue(fieldName));
        }
        arr[i] = captured.value;
      }
      return { kind: "value", value: arr };
    }
    if (isBoxedPrimitive(val)) {
      return captureSearchValue(
        val.valueOf(),
        key,
        fieldName,
        depth,
        call,
        false,
        false,
        insideBranch,
        allowUndefinedOmit,
      );
    }
    checkPlain(call, val, "`filter`");
    const keys = Object.keys(val);
    const copy = Object.create(null) as Record<string, unknown>;
    const childInsideBranch = insideBranch || isBranchObject;
    for (const childKey of keys) {
      const childVal = (val as Record<string, unknown>)[childKey];
      const childField = isBranchObject ? childKey : fieldName;
      const captured = captureSearchValue(
        childVal,
        childKey,
        childField,
        depth + 1,
        call,
        true,
        false,
        childInsideBranch,
        !childInsideBranch,
      );
      if (captured.kind === "unset") {
        if (childInsideBranch) {
          throw new TypeError(noFilterValue(childField));
        }
        continue;
      }
      copy[childKey] = captured.value;
    }
    return { kind: "value", value: copy };
  }
  throw new TypeError(noFilterValue(fieldName));
}

/**
 * Captures every filter member once into a plain object graph (no getters, no `toJSON`, no
 * non-enumerable properties) and records top-level keys that resolved to `undefined` in `unset`.
 */
export function captureSearchFilter(
  call: string,
  filter: unknown,
): { filter: Record<string, unknown>; unset: string[] } {
  checkPlain(call, filter, "`filter`");
  const out = Object.create(null) as Record<string, unknown>;
  const unset: string[] = [];
  for (const name of Object.keys(filter as Record<string, unknown>)) {
    const raw = (filter as Record<string, unknown>)[name];
    const captured = captureSearchValue(raw, name, name, 0, call, true, false, false, true);
    if (captured.kind === "unset") {
      unset.push(name);
    } else {
      out[name] = captured.value;
    }
  }
  return { filter: out, unset };
}

function captureStrictValue(
  val: unknown,
  key: string,
  topKey: string,
  depth: number,
  onNoValue: (k: string) => Error,
  onBadObject: (k: string, plainWithHidden: boolean) => Error,
  allowToJson = true,
): unknown {
  if (depth > MAX_CAPTURE_DEPTH) {
    throw onBadObject(topKey, false);
  }
  if (typeof val === "string" || typeof val === "boolean") {
    return val;
  }
  if (typeof val === "bigint") {
    throw onBadObject(topKey, false);
  }
  if (typeof val === "number") {
    if (!Number.isFinite(val)) {
      throw onNoValue(topKey);
    }
    return val;
  }
  if (val === undefined || val === null || typeof val === "function" || typeof val === "symbol") {
    throw onNoValue(topKey);
  }
  if (typeof val === "object") {
    if (allowToJson) {
      // Honor `toJSON` (including on arrays and Dates) via a single property read before copying.
      const toJson: unknown = (val as { toJSON?: unknown }).toJSON;
      if (typeof toJson === "function") {
        const plain = isPlainObject(val);
        if (plain) {
          if (Object.getOwnPropertyNames(val).length !== Object.keys(val).length) {
            throw onBadObject(topKey, true);
          }
          if (Object.keys(val).length !== 1) {
            throw onBadObject(topKey, false);
          }
        }
        const serialized: unknown = (toJson as (k: string) => unknown).call(val, key);
        if (!plain && typeof serialized === "object" && serialized !== null) {
          if (!(Array.isArray(val) && Array.isArray(serialized))) {
            throw onBadObject(topKey, false);
          }
        }
        return captureStrictValue(serialized, key, topKey, depth, onNoValue, onBadObject, false);
      }
    }
    if (Array.isArray(val)) {
      const arr: unknown[] = new Array(val.length);
      for (let i = 0; i < val.length; i++) {
        arr[i] = captureStrictValue(
          val[i],
          String(i),
          topKey,
          depth + 1,
          onNoValue,
          onBadObject,
          true,
        );
      }
      return arr;
    }
    if (!isPlainObject(val)) {
      throw onBadObject(topKey, false);
    }
    if (Object.getOwnPropertyNames(val).length !== Object.keys(val).length) {
      throw onBadObject(topKey, true);
    }
    const keys = Object.keys(val);
    if (keys.length === 0) {
      throw onNoValue(topKey);
    }
    const copy = Object.create(null) as Record<string, unknown>;
    for (const childKey of keys) {
      const childVal = (val as Record<string, unknown>)[childKey];
      copy[childKey] = captureStrictValue(
        childVal,
        childKey,
        topKey,
        depth + 1,
        onNoValue,
        onBadObject,
        true,
      );
    }
    return copy;
  }
  throw onNoValue(topKey);
}

/**
 * Captures an `authorize()` filter override once into a plain object graph so getters and
 * non-enumerable members cannot drift between validation, field collection, merging, and dispatch.
 */
export function captureAuthorizeFilter(
  override: AnyDoc,
  onNoValue: (key: string) => Error,
  onBadValue: (key: string) => Error,
): AnyDoc {
  const out = Object.create(null) as AnyDoc;
  // Also top-level non-enumerable properties: capture them into enumerable entries so an
  // authorize() filter never silently drops a restriction; nested branches still fail closed.
  for (const key of Object.getOwnPropertyNames(override)) {
    const raw = override[key];
    const captured = captureStrictValue(raw, key, key, 0, onNoValue, (k) => onBadValue(k), true);
    try {
      JSON.stringify(captured);
    } catch {
      throw onBadValue(key);
    }
    out[key] = captured;
  }
  return out;
}

/**
 * A filter as JSON, and the names that JSON left out. Each value is captured once, and under its
 * name, which a `toJSON` is told.
 */
export function filterJson(
  entries: [string, unknown][],
  call = "search",
): { json: string; unset: string[] } {
  const obj = Object.create(null) as Record<string, unknown>;
  for (const [name, value] of entries) {
    obj[name] = value;
  }
  const { filter, unset } = captureSearchFilter(call, obj);
  return { json: JSON.stringify(filter), unset };
}

export type PreparedSearch = {
  snap: Record<string, unknown>;
  captured: { filter: Record<string, unknown>; unset: string[] } | undefined;
};

/** Snapshots options and captures `filter` once so getters are never double-read across validation and dispatch. */
export function prepareSearchCall(opts: object | undefined, call: string): PreparedSearch {
  const snap = snapshotOptions(opts);
  const rawFilter = snap["filter"];
  const captured =
    rawFilter !== undefined && rawFilter !== null
      ? captureSearchFilter(call, rawFilter)
      : undefined;
  return { snap, captured };
}

/** Builds a native JSON command from a `PreparedSearch` without re-reading caller options. */
export function preparedCommand(
  op: string,
  prepared: PreparedSearch,
  extra?: Record<string, unknown>,
  omitNulls = false,
): Record<string, unknown> {
  const body = Object.create(null) as Record<string, unknown>;
  body["op"] = op;
  if (extra) {
    Object.assign(body, extra);
  }
  for (const [k, v] of Object.entries(prepared.snap)) {
    if ((!omitNulls || v !== null) && k !== "signal" && k !== "filter") {
      body[k] = v;
    }
  }
  if (prepared.captured) {
    body["filter"] = prepared.captured.filter;
    if (prepared.captured.unset.length > 0) {
      body["unset_filters"] = prepared.captured.unset;
    }
  } else if (!omitNulls && prepared.snap["filter"] === null) {
    body["filter"] = null;
  }
  return body;
}

/**
 * A search as JSON has it. That drops a filter that is undefined, and only the index knows which of your
 * names is the customer. So it gets the names that were dropped, and refuses that one. Client-side
 * `signal` is stripped before serializing to the engine.
 */
export function searchBody<T extends { filter?: object | null; signal?: unknown }>(
  request: T,
  call = "search",
): Omit<T, "signal"> & { unset_filters?: string[] } {
  const snap = snapshotOptions(request);
  delete snap["signal"];
  const rawFilter = snap["filter"];
  if (rawFilter === undefined || rawFilter === null) {
    return snap as Omit<T, "signal">;
  }
  const { filter, unset } = captureSearchFilter(call, rawFilter);
  snap["filter"] = filter;
  if (unset.length > 0) {
    snap["unset_filters"] = unset;
  }
  return snap as Omit<T, "signal"> & { unset_filters?: string[] };
}

/**
 * The filter of a sync, captured once into a plain object so changing getters or non-enumerable
 * members cannot widen a sync after validation and delete another customer's documents.
 */
export function syncFilter(opts: object): object {
  checkSyncOptions(opts);
  if (!("filter" in opts)) {
    return {};
  }
  const rawFilter: unknown = (opts as { filter?: unknown }).filter;
  if (rawFilter === undefined || rawFilter === null || typeof rawFilter !== "object") {
    throw new TypeError("sync: `filter` has no value; leave it out to cover the whole index");
  }
  checkPlain("sync", rawFilter, "`filter`");
  const keys = Object.keys(rawFilter);
  if (keys.length === 0) {
    throw new TypeError("sync: `filter` has no value; leave it out to cover the whole index");
  }
  const out = Object.create(null) as Record<string, unknown>;
  const noVal = (k: string) =>
    new TypeError(`sync: ${noFilterValue(k)}; leave the key out to cover every value of it`);
  const badObj = (k: string, plainWithHidden: boolean) =>
    plainWithHidden
      ? new TypeError(
          "sync: `filter` must be a plain object, such as { ... }, with enumerable members",
        )
      : noVal(k);
  for (const key of keys) {
    const raw = (rawFilter as Record<string, unknown>)[key];
    out[key] = captureStrictValue(raw, key, key, 0, noVal, badObj);
  }
  return out;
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
