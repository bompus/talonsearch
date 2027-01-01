import { expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { startEngine, WasmEngine } from "../src/browser/wasm-engine.ts";
import { readIds } from "../src/ids.ts";

test("WasmEngine rejects malformed/truncated JSON and invalid UTF-8 cleanly", () => {
  const wasmPath = path.resolve(import.meta.dir, "../dist/talonsearch.wasm");
  expect(fs.existsSync(wasmPath), `missing compiled WASM artifact at ${wasmPath}`).toBe(true);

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
  const up = JSON.parse(engine.run(enc.encode('{"op":"upsert","doc":{"id":1,"title":"mug"}}'))) as {
    ok: boolean;
    count: number;
  };
  expect(up).toEqual({ ok: true, count: 1 });
  const ids = readIds<number>(engine.searchIds(enc.encode('{"q":"mug"}')));
  expect(ids.total_hits).toBe(1);
  expect(Array.from(ids.ids)).toEqual([1]);
});

test("only the engines for every language search inside Chinese, Japanese and Korean text", () => {
  const load = (name: string) =>
    new WebAssembly.Module(fs.readFileSync(path.resolve(import.meta.dir, `../dist/${name}.wasm`)));
  const found = (engine: WasmEngine, q: string) => {
    const asked = new TextEncoder().encode(JSON.stringify({ op: "search", q }));
    return (JSON.parse(engine.run(asked)) as { search: { total_hits: number } }).search.total_hits;
  };
  const doc = { id: 1, title: "東京タワー", body: "Rust検索 guide" };
  const upsert = new TextEncoder().encode(JSON.stringify({ op: "upsert", doc }));

  const full = startEngine(load("talonsearch"), "", true);
  full.run(upsert);
  expect(
    ["東京タワー", "東京*", "東京", "タワー", "rust", "検索"].map((q) => found(full, q)),
  ).toEqual([1, 1, 1, 1, 1, 1]);

  // Here a run of such characters, with the letters beside it, is one word.
  const small = startEngine(load("talonsearch-en"), "", false);
  small.run(upsert);
  expect(
    ["東京タワー", "東京*", "東京", "タワー", "rust", "guide"].map((q) => found(small, q)),
  ).toEqual([1, 1, 0, 0, 0, 1]);
  expect(() => startEngine(load("talonsearch-en"), "", true)).toThrow("take talonsearch.wasm");
});

test("an engine that lacks what a page asks of it names those that have it", () => {
  const load = (name: string) =>
    new WebAssembly.Module(fs.readFileSync(path.resolve(import.meta.dir, `../dist/${name}.wasm`)));
  for (const end of ["", "-en"]) {
    expect(() => WasmEngine.fromBundle(load(`talonsearch${end}`), new Uint8Array(64))).toThrow(
      "talonsearch-bundle.wasm and talonsearch-bundle-en.wasm can",
    );
    expect(() => new WasmEngine(load(`talonsearch-bundle${end}`), "")).toThrow(
      "talonsearch.wasm and talonsearch-en.wasm take documents",
    );
  }
});
