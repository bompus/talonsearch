import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import * as bunFfi from "bun:ffi";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { WasmEngine } from "../src/browser/wasm-engine.ts";
import { readIds } from "../src/ids.ts";
import { cstr, nativeLibFilename, ownLibrary } from "../src/native-core.ts";
import { loadBunBackend } from "../src/native-ffi.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { AnyDoc, Filter } from "../src/types.ts";

let dir = "";
let index: TalonNativeIndex<AnyDoc>;

beforeAll(() => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_adversarial_"));
  index = TalonNativeIndex.createEmpty(path.join(dir, "main"), {
    schema: { fields: { title: "title", category: "filter", tenant_id: "customer" } },
  });
  index.upsert([
    { id: 1, title: "Enamel Mug", category: "kitchen", tenant_id: 7 },
    { id: 2, title: "Camp Stove", category: "outdoor", tenant_id: 8 },
  ]);
});

afterAll(() => {
  index.close();
  fs.rmSync(dir, { recursive: true, force: true });
});

describe("adversarial TypeScript wrapper and raw FFI boundaries", () => {
  test("double close and use-after-close fail cleanly without crashing", () => {
    const disposable = TalonNativeIndex.createEmpty<AnyDoc>(path.join(dir, "closable"));
    disposable.upsert({ id: 1, title: "hello" });
    disposable.close();
    // Repeated close is idempotent.
    expect(() => disposable.close()).not.toThrow();

    const closedMsg = "closed";
    expect(() => disposable.search("hello")).toThrow(closedMsg);
    expect(() => disposable.searchStructured({ query: { kind: "match_all" } })).toThrow(closedMsg);
    expect(() => disposable.msearch([{ q: "hello" }])).toThrow(closedMsg);
    expect(() => disposable.searchIds("hello")).toThrow(closedMsg);
    expect(() => disposable.complete("hel")).toThrow(closedMsg);
    expect(() => disposable.upsert({ id: 2, title: "x" })).toThrow(closedMsg);
    expect(() => disposable.update(1, { title: "y" })).toThrow(closedMsg);
    expect(() => disposable.delete(1)).toThrow(closedMsg);
    expect(() => disposable.getDoc(1)).toThrow(closedMsg);
    expect(() => disposable.getDocs([1])).toThrow(closedMsg);
    expect(() => disposable.sync([{ id: 1 }])).toThrow(closedMsg);
    expect(() => disposable.stats()).toThrow(closedMsg);
    expect(() => disposable.persist()).toThrow(closedMsg);
    expect(() => disposable.flush()).toThrow(closedMsg);
    expect(() => disposable.compact()).toThrow(closedMsg);
    expect(() => TalonNativeIndex.searchIndexes({ a: index, b: disposable }, "hello")).toThrow(
      closedMsg,
    );
    expect(() => TalonNativeIndex.completeIndexes({ a: index, b: disposable }, "hel")).toThrow(
      closedMsg,
    );
  });

  test("invalid document IDs are rejected across write and lookup APIs", () => {
    const badIds: unknown[] = [
      -1,
      -0.5,
      1.5,
      Number.NaN,
      Number.POSITIVE_INFINITY,
      Number.NEGATIVE_INFINITY,
      Number.MAX_SAFE_INTEGER + 1,
      Number.MIN_SAFE_INTEGER,
      null,
      true,
      {},
      [],
    ];
    for (const id of badIds) {
      expect(() => index.upsert({ id: id as number, title: "bad" })).toThrow();
      expect(() => index.update({ id: id as number, title: "bad" })).toThrow();
      if (!Array.isArray(id)) {
        expect(() => index.update(id as number, { title: "bad" })).toThrow();
        expect(() => index.delete(id as number)).toThrow();
      }
      expect(() => index.delete([id as number])).toThrow();
      expect(() => index.getDoc(id as number)).toThrow();
      expect(() => index.getDocs([id as number])).toThrow();
    }
    // Valid index state is untouched.
    expect(index.stats().documents).toBe(2);
  });

  test("non-plain objects are refused across native wrapper boundaries", () => {
    class CustomOpts {
      limit = 5;
    }
    const nonPlain: unknown[] = [
      new CustomOpts(),
      new Map([["limit", 5]]),
      new Set(["a"]),
      new Date(),
      /regex/,
      [1, 2],
      Object.defineProperty({}, "filter", { value: { tenant_id: 7 }, enumerable: false }),
      Object.create({ limit: 5 }),
    ];
    const at = path.join(dir, "never-created");
    for (const bad of nonPlain) {
      expect(() => TalonNativeIndex.openOrCreate(at, bad as object)).toThrow(
        "must be a plain object",
      );
      expect(() => TalonNativeIndex.createEmpty(at, bad as object)).toThrow(
        "must be a plain object",
      );
      expect(() => index.search("mug", bad as object)).toThrow("must be a plain object");
      expect(() => index.searchIds("mug", bad as object)).toThrow("must be a plain object");
      expect(() => index.complete("mu", bad as object)).toThrow("must be a plain object");
      expect(() => index.sync([], bad as object)).toThrow("must be a plain object");
      expect(() => index.search("mug", { filter: bad as Filter })).toThrow(
        "must be a plain object",
      );
    }
    expect(fs.existsSync(at)).toBe(false);
  });

  test("raw FFI backend rejects malformed, truncated, deeply nested JSON and invalid UTF-8", () => {
    const srcDir = path.resolve(import.meta.dir, "../src");
    const libPath = process.env["TALONSEARCH_LIB_PATH"] || ownLibrary(srcDir, nativeLibFilename());
    if (!libPath) {
      throw new Error("native library not found for raw FFI boundary test");
    }
    const backend = loadBunBackend(bunFfi, libPath);

    const badDir = path.join(dir, "raw-bad-schema");
    const deep = `${'{"a":'.repeat(260)}1${"}".repeat(260)}`;
    for (const badSchema of ["{bad", '{"fields":{"a":', deep]) {
      expect(backend.createEmpty(badDir, badSchema)).toBeFalsy();
      expect(backend.lastError()).toBeTruthy();
    }
    expect(fs.existsSync(badDir)).toBe(false);

    const handle = backend.createEmpty(path.join(dir, "raw-ok"), "{}");
    expect(handle).toBeTruthy();
    try {
      const invalidUtf8 = new Uint8Array([0xff, 0xfe, 0x00]);
      const emptyCmd = new Uint8Array([0x00]);
      const deepCmd = cstr(`{"op":"search","q":"mug","filter":${deep}}`);
      const badPayloads: Uint8Array[] = [
        invalidUtf8,
        emptyCmd,
        cstr("{not json"),
        cstr('{"op":"search","q":'),
        cstr("[]"),
        cstr("null"),
        deepCmd,
        cstr('{"op":"upsert","doc":{"id":9007199254740992}}'),
      ];

      for (const payload of badPayloads) {
        const execAnswer = JSON.parse(backend.execJson(handle, payload) ?? "{}") as {
          ok: boolean;
        };
        expect(execAnswer.ok).toBe(false);

        const severalAnswer = JSON.parse(backend.execJsonSeveral([handle], payload) ?? "{}") as {
          ok: boolean;
        };
        expect(severalAnswer.ok).toBe(false);

        expect(() => readIds(backend.searchIds(handle, payload))).toThrow();
      }

      // Empty and oversized handle lists fail cleanly at the wrapper and FFI boundaries.
      expect(() => TalonNativeIndex.searchIndexes({}, "mug")).toThrow(RangeError);
      expect(() =>
        backend.execJsonSeveral([], cstr('{"op":"search","indexes":[],"q":"mug"}')),
      ).toThrow();

      const tooMany = Array.from({ length: 65 }, () => handle);
      const tooManyAnswer = JSON.parse(
        backend.execJsonSeveral(tooMany, cstr('{"op":"search","indexes":[],"q":"mug"}')) ?? "{}",
      ) as { ok: boolean };
      expect(tooManyAnswer.ok).toBe(false);

      // Valid command still works after all hostile inputs.
      const ok = JSON.parse(
        backend.execJson(handle, cstr('{"op":"upsert","doc":{"id":10,"title":"ok"}}')) ?? "{}",
      ) as { ok: boolean; count: number };
      expect(ok).toEqual({ ok: true, count: 1 });
    } finally {
      backend.close(handle);
    }
  });

  test("readIds rejects truncated, misaligned, oversized, and unsafe-ID buffers", () => {
    // Truncated / misaligned lengths.
    for (const byteLength of [0, 1, 4, 7, 12]) {
      expect(() => readIds(new ArrayBuffer(byteLength))).toThrow(RangeError);
    }

    // Crafted header whose JSON byte length exceeds the buffer.
    const hugeLen = new ArrayBuffer(16);
    new Uint32Array(hugeLen)[0] = 1024;
    expect(() => readIds(hugeLen)).toThrow(RangeError);

    // Non-zero high 32-bit length word.
    const highBits = new ArrayBuffer(16);
    new Uint32Array(highBits)[1] = 1;
    expect(() => readIds(highBits)).toThrow(RangeError);

    // Misaligned jsonBytes (not a multiple of 8).
    const unaligned = new ArrayBuffer(16);
    new Uint32Array(unaligned)[0] = 3;
    expect(() => readIds(unaligned)).toThrow(RangeError);

    // Truncated/malformed JSON inside a properly framed buffer.
    const badJsonBuf = new ArrayBuffer(16);
    new Uint32Array(badJsonBuf)[0] = 8;
    new Uint8Array(badJsonBuf, 8, 8).set(new TextEncoder().encode("{bad    "));
    expect(() => readIds(badJsonBuf)).toThrow(SyntaxError);

    // Framed error JSON throws an Error carrying `code`.
    const errText = '{"ok":false,"code":"invalid_request","error":"bad query"}       ';
    const errBuf = new ArrayBuffer(8 + errText.length);
    new Uint32Array(errBuf)[0] = errText.length;
    new Uint8Array(errBuf, 8).set(new TextEncoder().encode(errText));
    expect(() => readIds(errBuf)).toThrow("bad query");

    // Numeric ID exceeding Number.MAX_SAFE_INTEGER throws RangeError.
    const okHead = '{"total_hits":1}';
    const unsafeBuf = new ArrayBuffer(8 + okHead.length + 8);
    const words = new Uint32Array(unsafeBuf);
    words[0] = okHead.length;
    new Uint8Array(unsafeBuf, 8, okHead.length).set(new TextEncoder().encode(okHead));
    const idOffset = (8 + okHead.length) / 4;
    words[idOffset] = 0;
    words[idOffset + 1] = 0x20_0000; // 2^53
    expect(() => readIds(unsafeBuf)).toThrow(RangeError);
  });

  test("WasmEngine rejects malformed/truncated JSON and invalid UTF-8 cleanly when built", () => {
    const wasmPath = path.resolve(import.meta.dir, "../dist/talonsearch.wasm");
    if (!fs.existsSync(wasmPath)) {
      return;
    }
    const module = new WebAssembly.Module(fs.readFileSync(wasmPath));
    const deep = `${'{"a":'.repeat(260)}1${"}".repeat(260)}`;

    for (const badSchema of ["{bad", '{"fields":{"a":', deep]) {
      expect(() => new WasmEngine(module, badSchema)).toThrow();
    }

    const engine = new WasmEngine(module, "");
    const enc = new TextEncoder();
    const invalidUtf8 = new Uint8Array([0xff, 0xfe]);
    for (const payload of [
      invalidUtf8,
      new Uint8Array(),
      enc.encode("{bad"),
      enc.encode('{"op":"search","q":'),
      enc.encode(`{"op":"search","q":"mug","filter":${deep}}`),
    ]) {
      const answer = JSON.parse(engine.run(payload)) as { ok: boolean };
      expect(answer.ok).toBe(false);
      // `searchIds` returns a framed JSON error even on invalid UTF-8, never a RangeError.
      let caught: unknown;
      try {
        readIds(engine.searchIds(payload));
      } catch (err) {
        caught = err;
      }
      expect(caught).toBeInstanceOf(Error);
      expect(caught).not.toBeInstanceOf(RangeError);
    }

    // Valid upsert + searchIds still succeed afterwards.
    const up = JSON.parse(
      engine.run(enc.encode('{"op":"upsert","doc":{"id":1,"title":"mug"}}')),
    ) as { ok: boolean; count: number };
    expect(up).toEqual({ ok: true, count: 1 });
    const ids = readIds<number>(engine.searchIds(enc.encode('{"q":"mug"}')));
    expect(ids.total_hits).toBe(1);
    expect(Array.from(ids.ids)).toEqual([1]);
  });
});
