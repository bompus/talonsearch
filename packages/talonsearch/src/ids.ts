import type { DocId, MatchingIds } from "./types.ts";

/** High half of the first integer past `Number.MAX_SAFE_INTEGER`. */
const UNSAFE_HIGH = 0x20_0000;
const decoder = new TextDecoder();

interface Head {
  ok?: false;
  code?: string;
  error?: string;
  total_hits: number;
  ids?: (string | number)[];
  scores?: number[];
}

/**
 * Reads what the engine packs: how many bytes of JSON follow, the JSON, then 8 bytes for each ID, low
 * byte first. Text IDs are in the JSON. The numbers are changed in place, so `packed` belongs to the
 * result.
 */
export function readIds<Id extends DocId>(packed: ArrayBuffer): MatchingIds<Id> {
  if (packed.byteLength < 8 || packed.byteLength % 8 !== 0) {
    throw new RangeError(`packed IDs response has invalid length (${packed.byteLength} bytes)`);
  }
  const words = new Uint32Array(packed, 0, 2);
  // JSON of 4 GiB would not fit in a string, so its length has no high half.
  const jsonBytes = words[0] ?? 0;
  if ((words[1] ?? 0) !== 0 || jsonBytes % 8 !== 0 || jsonBytes > packed.byteLength - 8) {
    throw new RangeError(
      `packed IDs JSON header length ${jsonBytes} is invalid for buffer of ${packed.byteLength} bytes`,
    );
  }
  const json = decoder.decode(new Uint8Array(packed, 8, jsonBytes));
  const { ok, code, error, ...head } = JSON.parse(json) as Head;
  if (ok === false) {
    throw Object.assign(new Error(error), { code });
  }
  if (head.ids) {
    return head as unknown as MatchingIds<Id>;
  }
  const ids = new Float64Array(packed, 8 + jsonBytes);
  const halves = new Uint32Array(packed, 8 + jsonBytes);
  for (let i = 0; i < ids.length; i++) {
    const low = halves[i * 2]!;
    const high = halves[i * 2 + 1]!;
    if (high >= UNSAFE_HIGH) {
      const id = (BigInt(high) << 32n) | BigInt(low);
      throw new RangeError(
        `document id ${id} exceeds Number.MAX_SAFE_INTEGER (${Number.MAX_SAFE_INTEGER})`,
      );
    }
    ids[i] = high * 0x1_0000_0000 + low;
  }
  return { ...head, ids } as unknown as MatchingIds<Id>;
}
