import type { AnyDoc } from "./types.ts";

/** The document does not fit in the buffer. */
export const NO_ROOM = -1;
/** What JSON may have to escape. A pair of surrogates needs nothing, but one alone does. */
// oxlint-disable-next-line no-control-regex -- JSON escapes these.
const MAY_ESCAPE = /["\\\u0000-\u001f\ud800-\udfff]/;
/** Up to this length, a loop is faster than a call that converts the text. */
const SHORT_TEXT = 32;
/** Of a whole number that fits in 31 bits. */
const MOST_DIGITS = 10;
const MAX_KEYS = 1_000;
const keys = new Map<string, Uint8Array>();

/** `,"key":` as bytes. */
function keyBytes(key: string): Uint8Array {
  let bytes = keys.get(key);
  if (!bytes) {
    if (keys.size >= MAX_KEYS) {
      keys.clear();
    }
    bytes = Buffer.from(`,${JSON.stringify(key)}:`);
    keys.set(key, bytes);
  }
  return bytes;
}

function writeText(text: string, buf: Buffer, start: number): number {
  // UTF-8 takes three bytes for a UTF-16 unit at most.
  if (start + text.length * 3 + 2 > buf.length) {
    return NO_ROOM;
  }
  let at = start;
  buf[at++] = 0x22;
  if (text.length <= SHORT_TEXT) {
    let i = 0;
    for (; i < text.length; i++) {
      const c = text.charCodeAt(i);
      if (c < 0x20 || c > 0x7e || c === 0x22 || c === 0x5c) {
        break;
      }
      buf[at++] = c;
    }
    if (i === text.length) {
      buf[at++] = 0x22;
      return at;
    }
    at = start + 1;
  }
  if (MAY_ESCAPE.test(text)) {
    return writeRaw(JSON.stringify(text), buf, start);
  }
  at += buf.write(text, at);
  buf[at++] = 0x22;
  return at;
}

function writeRaw(json: string, buf: Buffer, start: number): number {
  return start + json.length * 3 > buf.length ? NO_ROOM : start + buf.write(json, start);
}

function writeWhole(n: number, buf: Buffer, start: number): number {
  let end = start + 1;
  for (let rest = n; rest >= 10; rest = (rest / 10) | 0) {
    end++;
  }
  for (let at = end - 1, rest = n; at >= start; at--) {
    const next = (rest / 10) | 0;
    buf[at] = 0x30 + rest - next * 10;
    rest = next;
  }
  return end;
}

/**
 * Writes what `JSON.stringify(doc)` gives at `start`, and returns where it ends, or `NO_ROOM`. In Bun this
 * takes the same time but leaves no text behind, which Bun would keep for thousands of documents.
 */
export function writeJson(doc: object, buf: Buffer, start: number): number {
  const proto: unknown = Object.getPrototypeOf(doc);
  if ((proto !== Object.prototype && proto !== null) || "toJSON" in doc) {
    return writeRaw(JSON.stringify(doc), buf, start);
  }
  let at = start;
  for (const name of Object.keys(doc)) {
    const v: unknown = (doc as AnyDoc)[name];
    const isWhole = typeof v === "number" && v >= 0 && (v | 0) === v;
    if (typeof v !== "string" && !isWhole) {
      // With its name, which a `toJSON` is told. A field without a value gives `{}`.
      const field = JSON.stringify({ [name]: v });
      if (field.length > 2) {
        at = writeRaw(`,${field.slice(1, -1)}`, buf, at);
        if (at === NO_ROOM) {
          return NO_ROOM;
        }
      }
      continue;
    }
    const key = keyBytes(name);
    if (at + key.length + MOST_DIGITS > buf.length) {
      return NO_ROOM;
    }
    for (let i = 0; i < key.length; i++) {
      buf[at++] = key[i]!;
    }
    at = typeof v === "string" ? writeText(v, buf, at) : writeWhole(v, buf, at);
    if (at === NO_ROOM) {
      return NO_ROOM;
    }
  }
  if (at + 2 > buf.length) {
    return NO_ROOM;
  }
  // The first field put a comma there.
  buf[start] = 0x7b; // {
  at = Math.max(at, start + 1);
  buf[at++] = 0x7d; // }
  return at;
}
