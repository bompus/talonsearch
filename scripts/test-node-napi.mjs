// Cross-platform Node.js smoke & safety test for zero-dep Node-API (`process.dlopen`),
// `state.shm` live reader sync, `writer.lock` single-writer enforcement, and TypedArray/handle guards.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { checkFilterWays } from "../packages/talonsearch/test/filter-ways.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const { TalonNativeIndex } = await import(
  pathToFileURL(path.join(root, "packages/talonsearch/dist/native.js")).href
);

const libName =
  process.platform === "darwin"
    ? "libtalonsearch_ffi.dylib"
    : process.platform === "win32"
      ? "talonsearch_ffi.dll"
      : "libtalonsearch_ffi.so";
const libPath = path.join(root, "target", "release", libName);

// Each in a process of its own, where a worker is the first to load the library, and ends.
for (const end of ["return", "exit", "terminate"]) {
  const program = path.join(root, "packages/talonsearch/test/worker-end.mjs");
  const client = path.join(root, "packages/talonsearch/dist/native.js");
  const run = spawnSync(process.execPath, [program, client, libPath, end], { stdio: "inherit" });
  assert.deepEqual([run.status, run.signal], [0, null], `the first worker's end: ${end}`);
}

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "talon_node_napi_"));
try {
  const old = path.join(tmp, "old");
  fs.cpSync(path.join(root, "crates/talonsearch-core/tests/formats/2/index"), old, {
    recursive: true,
  });
  assert.throws(() => TalonNativeIndex.open(old, { libPath }), /`upgrade`/);
  const upgraded = TalonNativeIndex.upgrade(old, { libPath });
  assert.equal(upgraded.search("creme jose", { need_exact_total: true }).total_hits, 70);
  upgraded.close();

  checkFilterWays(TalonNativeIndex, tmp, { libPath });

  const dir = path.join(tmp, "idx");
  assert.match(TalonNativeIndex.version(libPath), /^\d+\.\d+\.\d+\+.+$/);
  const info = TalonNativeIndex.buildInfo(libPath);
  assert.equal(info.build_version, `${info.version}+${info.git_sha}`);
  const fields = {
    tenant_id: "customer",
    status: "filter",
    year: "number",
    code: "code",
    title: "title",
    body: "text",
  };
  const idx = TalonNativeIndex.openOrCreate(dir, { schema: { fields }, libPath });
  const reader = TalonNativeIndex.openReadOnlyLive(dir, { libPath });

  // Single-writer OS lock prevents opening a second writable handle on the same directory
  assert.throws(() => TalonNativeIndex.open(dir, { libPath }));

  idx.upsert([
    {
      id: 1,
      tenant_id: 7,
      status: "active",
      year: 2026,
      code: "LAW-1",
      title: "Paid Family Leave",
      body: "Registered nurses qualify for paid family leave.",
    },
    {
      id: 2,
      tenant_id: 7,
      status: "active",
      year: 2026,
      code: "POL-2",
      title: "Overtime Policy",
      body: "California overtime rules and schedules.",
    },
  ]);

  // Live reader observes writer WAL updates immediately via state.shm
  const liveRes = reader.search("family", { limit: 5, filter: { tenant_id: 7 } });
  assert.equal(liveRes.hits.length, 1);
  assert.equal(liveRes.hits[0]?.id, 1);

  const matching = reader.searchIds("family");
  assert.deepEqual([matching.total_hits, ...matching.ids], [1, 1]);

  const ms = idx.msearch([{ q: "family", include_docs: true }, { q: "overtime" }]);
  assert.equal(ms.results.length, 2);
  assert.equal(ms.results[0]?.hits[0]?.doc?.title, "Paid Family Leave");

  const docs = idx.getDocs([1, 2, 999]);
  assert.deepEqual(
    docs.map((/** @type {{ id: number } | null} */ d) => d?.id ?? null),
    [1, 2, null],
  );

  idx.delete([2]);
  assert.equal(reader.getDoc(2), null);
  assert.throws(() => reader.search(`"${"family ".repeat(257)}"`), /the most is 256/);

  // Multi-byte UTF-8 JSON payloads spanning the 512-byte Node-API stack boundary must never truncate
  for (let pad = 0; pad < 6; pad++) {
    const body = `${"a".repeat(380 + pad)}${"é".repeat(40)} multiutf8_ok`;
    idx.upsert([
      {
        id: 100 + pad,
        tenant_id: 7,
        status: "active",
        year: 2026,
        title: `UTF8 Boundary ${pad}`,
        body,
      },
    ]);
    const got = reader.getDoc(100 + pad);
    assert.equal(got?.body, body, `UTF-8 boundary pad=${pad} corrupted`);
  }

  // Direct low-level Node-API safety checks (wrong TypedArray, forged handle, double-close)
  /** @type {{ exports: Record<string, (...args: unknown[]) => unknown> }} */
  const mod = { exports: {} };
  process.dlopen(mod, libPath);
  const addon = /** @type {{
    openOrCreate: (dir: string, schema: string) => unknown;
    openReadOnlyLive: (dir: string) => unknown;
    searchFiltered: (...args: unknown[]) => number;
    execJson: (handle: unknown, command: unknown) => string | null;
    execJsonSeveral: (command: unknown, ...handles: unknown[]) => string | null;
    searchIds: (handle: unknown, command: unknown) => ArrayBuffer;
    close: (handle: unknown) => void;
  }} */ (mod.exports);
  // A library of another version, in which the same function has another name and other arguments.
  const load = process.dlopen.bind(process);
  const otherPath = path.join(tmp, path.basename(libPath));
  fs.copyFileSync(libPath, otherPath);
  process.dlopen = (into) => {
    const { searchFiltered, ...others } = mod.exports;
    Object.assign(/** @type {{ exports: object }} */ (into).exports, others, {
      searchCustomer: searchFiltered,
    });
  };
  try {
    assert.throws(
      () => TalonNativeIndex.openOrCreate(path.join(tmp, "other"), { libPath: otherPath }),
      /expected TalonSearch exports were missing/,
    );
  } finally {
    process.dlopen = load;
  }
  assert.equal(fs.existsSync(path.join(tmp, "other")), false);
  const command = Buffer.from('{"op":"stats"}\0');
  assert.throws(() => addon.execJson(123n, command), TypeError);
  assert.throws(() => addon.execJson({}, command), TypeError);
  const ext = addon.openOrCreate(path.join(tmp, "idx2"), "{}");
  const totalBuf = new BigUint64Array(1);
  assert.throws(
    () =>
      addon.searchFiltered(
        ext,
        "family",
        5,
        0,
        0,
        null,
        new Uint8Array(64),
        new Float32Array(5),
        totalBuf,
      ),
    TypeError,
  );
  assert.throws(
    () =>
      addon.searchFiltered(
        ext,
        "family",
        5,
        0,
        0,
        null,
        new BigUint64Array(5),
        new Uint8Array(64),
        totalBuf,
      ),
    TypeError,
  );
  assert.throws(
    () =>
      addon.searchFiltered(
        ext,
        "family",
        5,
        0,
        0,
        null,
        new BigUint64Array(5),
        new Float32Array(5),
        new Uint8Array(8),
      ),
    TypeError,
  );
  const shared = addon.openReadOnlyLive(dir);
  const found = (/** @type {unknown} */ filter) =>
    addon.searchFiltered(
      shared,
      "family",
      5,
      0,
      0,
      filter,
      new BigUint64Array(5),
      new Float32Array(5),
      totalBuf,
    );
  assert.equal(found(null), 1);
  assert.equal(found('{"tenant_id":8}'), 0);
  assert.throws(() => found({ tenant_id: 8 }), TypeError);
  addon.close(shared);
  // @ts-expect-error The settings are JSON.
  assert.throws(() => addon.openOrCreate(path.join(tmp, "no-text"), {}), TypeError);
  assert.throws(() => addon.execJson(ext, '{"op":"stats"}'), TypeError);
  assert.throws(() => addon.execJson(ext, new Uint8Array(0)), TypeError);
  assert.throws(() => addon.execJson(ext, new Uint16Array(8)), TypeError);
  assert.throws(() => addon.execJson(ext, command.subarray(0, -1)), /zero/);
  assert.throws(() => addon.execJson(ext, Buffer.from('{"op":"stats"}\0\0')), /zero/);
  assert.throws(() => addon.execJson(ext, new Uint8Array([0xff, 0])), /UTF-8/);
  assert.match(
    addon.execJson(ext, Buffer.from('xx{"op":"stats"}\0').subarray(2)) ?? "",
    /"ok":true/,
  );
  assert.match(addon.execJson(ext, command) ?? "", /"ok":true/);
  assert.throws(() => addon.searchIds(ext, '{"q":"family"}'), TypeError);
  const unread = new BigUint64Array(addon.searchIds(ext, Buffer.from("{}\0")));
  assert.equal(unread.length, 1 + Number(unread[0]) / 8);
  addon.close(ext);
  addon.close(ext); // idempotent double-close
  assert.throws(() => addon.execJson(ext, command), /closed/i);

  const both = { now: idx, 2025: reader };
  /** @type {{ hits: { index: string, id: number }[] }} */
  const several = TalonNativeIndex.searchIndexes(both, "family");
  assert.deepEqual(several.hits.map((h) => `${h.index} ${h.id}`).toSorted(), ["2025 1", "now 1"]);
  assert.deepEqual(TalonNativeIndex.completeIndexes(both, "fami"), ["family"]);
  for (const count of [64, 65, 66, 200_000]) {
    const names = Array.from({ length: count }, (_, i) => `i${i}`);
    const many = Object.fromEntries(names.map((name) => [name, idx]));
    const search = () => TalonNativeIndex.searchIndexes(many, "family", { limit: 100 });
    if (count > 64) {
      assert.throws(search, new RegExp(`1 to 64 indexes; this one names ${count}$`));
    } else {
      assert.equal(search().hits.length, count);
    }
  }
  for (const count of [0, 65, 66, 500]) {
    const handles = Array.from({ length: count }, () => ext);
    assert.throws(
      () => addon.execJsonSeveral(command, ...handles),
      new RegExp(`1 to 64 indexes; this one names ${count}$`),
    );
  }
  assert.throws(() => addon.execJsonSeveral(command, ext), /closed/i);
  assert.throws(() => addon.execJsonSeveral(command, {}), TypeError);

  reader.close();
  idx.close();
  console.log(`Node-API + state.shm + writer.lock verified on ${process.platform}-${process.arch}`);
} finally {
  fs.rmSync(tmp, { recursive: true, force: true });
}
