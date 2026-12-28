// Indexes that an earlier version made: who builds them again, and what is left when that is stopped.
import { expect, test } from "bun:test";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { TalonHttpClient, TalonHttpError } from "../src/http.ts";
import { TalonNativeIndex } from "../src/native-bun.ts";
import { BIN, exe, freePort, project, run, tmpDir, until } from "./cli.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

const OLD_INDEX = path.resolve(
  import.meta.dir,
  "../../../crates/talonsearch-core/tests/formats/2/index",
);
const DAEMON = path.join(path.dirname(BIN), `talonsearchd${exe}`);
const schema = JSON.parse(fs.readFileSync(path.join(OLD_INDEX, "schema.json"), "utf8"));
const config = (names: string[]) => ({
  data_dir: "data",
  http: "none",
  indexes: Object.fromEntries(names.map((name) => [name, schema])),
});

function old(name: string, ...indexes: string[]): string {
  const dir = project(name, config(indexes));
  for (const index of indexes) {
    fs.cpSync(OLD_INDEX, path.join(dir, "data", index), { recursive: true });
  }
  return dir;
}

/** Makes an index of this version one of format 2, which has the same files. */
function makeOld(dir: string): void {
  for (const name of fs.readdirSync(dir)) {
    const meta = path.join(dir, name, "meta.json");
    if (fs.existsSync(meta)) {
      const text = fs.readFileSync(meta, "utf8");
      const old = text.replace(/"word_rules": \d+/, '"word_rules": 2');
      // The checksums would be those of the other text. A segment that a killed upgrade has left is old already.
      fs.writeFileSync(meta, old.replace(/,\s*"has_sums": true/, ""));
      fs.rmSync(path.join(dir, name, "sums.bin"), { force: true });
    }
  }
}

/** Spoils a block of documents. */
function damage(index: string): void {
  const file = path.join(index, "seg_2/docstore.bin");
  const bytes = fs.readFileSync(file);
  bytes.fill(0xff, 900, 909);
  fs.writeFileSync(file, bytes);
}

async function serving(
  dir: string,
  program: string,
  args: string[],
  check: (client: TalonHttpClient, log: () => string) => Promise<void>,
): Promise<void> {
  const port = await freePort();
  let log = "";
  const server: ChildProcess = spawn(program, args.concat("--http", `127.0.0.1:${port}`), {
    cwd: dir,
    stdio: ["ignore", "ignore", "pipe"],
  });
  server.stderr!.on("data", (data: Buffer) => (log += String(data)));
  try {
    const client = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${port}` });
    await until(
      () => `the server: ${log}`,
      () => client.health(),
    );
    await check(client, () => log);
  } finally {
    const gone = new Promise((done) => server.once("exit", done));
    server.kill();
    await gone;
  }
}

/** What the server answers a search of an index with. */
async function answer(client: TalonHttpClient, name: string): Promise<string> {
  return client.search(name, "creme jose").then(
    (found) => String(found.total_hits),
    (error: unknown) => (error instanceof TalonHttpError ? `${error.status} ${error.code}` : "?"),
  );
}

test("the server builds old indexes again when it starts, and says so", async () => {
  const dir = old("up-daemon", "one", "two");
  const args = ["--data-dir", "data"];
  // One that only reads waits for the program that writes them.
  await serving(dir, DAEMON, [...args, "--read-only-live"], async (reader, readerLog) => {
    expect(await reader.health()).toMatchObject({
      indexes: [],
      outdated: ["one", "two"],
    });
    expect(await answer(reader, "one")).toBe("503 index_outdated");
    expect(readerLog()).toContain("this server only reads");
    expect(run(dir, ["export", "one", "one.jsonl"]).json.documents).toBe(71);

    await serving(dir, DAEMON, args, async (client, log) => {
      for (const name of ["one", "two"]) {
        await until(
          () => `${name}: ${log()}`,
          async () => {
            expect(await answer(client, name)).toBe("70");
            return true;
          },
        );
        const said = `talonsearchd: index '${name}' was made by an earlier version (format 2)`;
        expect(log()).toContain(said);
        await until(
          () => `the reader: ${readerLog()}`,
          async () => {
            expect(await answer(reader, name)).toBe("70");
            return true;
          },
        );
      }
      const health = await client.health();
      expect(health).toMatchObject({ indexes: ["one", "two"] });
      expect(health).not.toHaveProperty("upgrading");
    });
  });
  await serving(dir, DAEMON, args, (_, log) => {
    expect(log()).not.toContain("earlier version");
    return Promise.resolve();
  });
});

test("the server answers for the others meanwhile, and goes on without one that is damaged", async () => {
  const dir = old("up-meanwhile", "hurt");
  const docs = Array.from({ length: 150_000 }, (_, i) =>
    JSON.stringify({ id: i + 1, title: `note ${i}`, body: `the text of ${i * 7919} and more` }),
  );
  fs.writeFileSync(path.join(dir, "a.jsonl"), docs.join("\n"));
  fs.writeFileSync(path.join(dir, "b.jsonl"), docs[0]!);
  const config = JSON.stringify({ data_dir: "data", indexes: { large: {}, small: {} } });
  fs.writeFileSync(path.join(dir, "talonsearch.json"), config);
  expect(run(dir, ["import", "large", "a.jsonl"]).code).toBe(0);
  expect(run(dir, ["import", "small", "b.jsonl"]).code).toBe(0);
  makeOld(path.join(dir, "data/large"));
  damage(path.join(dir, "data/hurt"));
  await serving(dir, DAEMON, ["--data-dir", "data"], async (client, log) => {
    const seen = new Set<string>();
    await until(
      () => `large: ${log()}`,
      async () => {
        expect((await client.search("small", "note")).total_hits).toBe(1);
        const state = await client.search("large", "note").then(
          () => "found",
          (error: unknown) => (error instanceof TalonHttpError ? error.code : "?"),
        );
        if (state !== "found") {
          seen.add(state ?? "?");
        }
        expect(state).toBe("found");
        return true;
      },
    );
    expect([...seen]).toEqual(["index_upgrading"]);
    expect(await answer(client, "hurt")).toBe("503 index_outdated");
    expect(await client.health()).toMatchObject({ outdated: ["hurt"] });
    expect(log()).toMatch(/index 'hurt' cannot be searched: the index is damaged/);
    await client.deleteIndex("hurt");
    expect(await answer(client, "hurt")).toBe("404 index_not_found");
  });
}, 60_000);

test("an index that another program has repaired meanwhile is not deleted, and is served again", async () => {
  const dir = old("up-repaired", "one", "two");
  const [one, two] = ["one", "two"].map((name) => path.join(dir, "data", name)) as [string, string];
  const file = path.join(one, "seg_2/docstore.bin");
  const whole = fs.readFileSync(file);
  damage(one);
  damage(two);
  await serving(dir, DAEMON, ["--data-dir", "data"], async (client, log) => {
    await until(log, async () => (await client.health()).outdated?.length === 2);
    fs.writeFileSync(file, whole);
    const index = TalonNativeIndex.upgrade<{ sku: string; name: string }, string>(one);
    try {
      index.upsert({ sku: "neu", name: "Crème" });
      const refused = await client.deleteIndex("one").catch((error: unknown) => error);
      expect(refused).toBeInstanceOf(TalonHttpError);
      expect(refused).toMatchObject({ status: 503, code: "index_busy" });
      expect(fs.existsSync(path.join(one, "manifest.json"))).toBe(true);
      expect(index.getDoc("neu")).toMatchObject({ name: "Crème" });
    } finally {
      index.close();
    }
    await until(log, async () => (await answer(client, "one")) === "71");
    // The other one is as it was, and nobody has it open.
    expect(await answer(client, "two")).toBe("503 index_outdated");
    await client.deleteIndex("two");
    expect(fs.existsSync(two)).toBe(false);
  });
});

test("`serve` and other commands that write do it too", async () => {
  const dir = old("up-serve", "one");
  const port = await freePort();
  const file = path.join(dir, "talonsearch.json");
  const settings = JSON.parse(fs.readFileSync(file, "utf8"));
  fs.writeFileSync(file, JSON.stringify({ ...settings, http: `127.0.0.1:${port}` }));
  const refused = run(dir, ["search", "one", "creme"]);
  expect([refused.code, refused.err]).toEqual([1, expect.stringContaining("talonsearch upgrade")]);

  const server = spawn(BIN, ["serve"], { cwd: dir, stdio: "ignore" });
  try {
    const client = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${port}` });
    await until("the index", async () => {
      expect((await client.search("one", "creme jose")).total_hits).toBe(70);
      return true;
    });
  } finally {
    const gone = new Promise((done) => server.once("exit", done));
    server.kill();
    await gone;
  }

  const other = old("up-import", "one");
  fs.writeFileSync(path.join(other, "a.jsonl"), JSON.stringify({ sku: "neu", name: "Crème" }));
  const imported = run(other, ["import", "one", "a.jsonl"]);
  expect([imported.code, imported.err]).toEqual([0, expect.stringContaining("built again in")]);
  expect(run(other, ["search", "one", "creme"]).json.total_hits).toBe(71);
});

test.skipIf(!PG_BIN)(
  "one that follows a table goes on from its saved position",
  async () => {
    const pg = path.join(tmpDir, "up-postgres");
    const [port, http] = [await freePort(), await freePort()];
    pgInit(pg, port);
    pgCtl(pg, "start");
    const url = `postgres://app@127.0.0.1:${port}/postgres`;
    const exec = (sql: string) => pgRun("psql", [url, "-qAtv", "ON_ERROR_STOP=1", "-c", sql]);
    try {
      exec("CREATE TABLE t (id int PRIMARY KEY, title text)");
      exec("INSERT INTO t SELECT g, 'first ' || g FROM generate_series(1, 5000) g");
      const dir = project("up-followed", {
        http: `127.0.0.1:${http}`,
        indexes: {
          followed: { source: { url, table: "t" } },
          polled: { source: { url, query: "SELECT id, title FROM t", every: "1s" } },
          own: {},
        },
      });
      const client = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${http}` });
      const serve = async (check: (log: () => string) => Promise<void>) => {
        let log = "";
        const server = spawn(BIN, ["serve"], { cwd: dir, stdio: ["ignore", "ignore", "pipe"] });
        server.stderr.on("data", (data: Buffer) => (log += String(data)));
        const gone = new Promise((done) => server.once("exit", done));
        try {
          await check(() => log);
        } finally {
          server.kill();
          await gone;
        }
        return log;
      };
      const both = (query: string, count: number) => async () => {
        for (const name of ["followed", "polled"]) {
          const found = await client.search(name, query, { need_exact_total: true });
          if (found.total_hits !== count) {
            return false;
          }
        }
        return true;
      };
      const first = await serve(async (log) => {
        await until(log, both("first", 5000));
        exec("UPDATE t SET title = 'second' WHERE id = 1");
        await until(log, both("second", 1));
        // The position is saved after a moment.
        await Bun.sleep(1500);
      });
      expect(first).toContain("`followed` filled from");
      const data = path.join(dir, "talonsearch-data");
      for (const name of ["followed", "polled"]) {
        makeOld(path.join(data, name));
      }
      exec("UPDATE t SET title = 'third' WHERE id = 2; DELETE FROM t WHERE id = 3");
      const second = await serve(async (log) => {
        await until(log, both("third", 1));
        await until(log, both("first", 4997));
        expect((await client.health()).indexes).toEqual(["followed", "own", "polled"]);
      });
      expect(second).toMatch(/`followed` was made by an earlier version/);
      expect(second).toMatch(/`polled` was built again in/);
      expect(second).not.toContain("filled from");

      // A damaged one is not served as if it were whole, and its source has all.
      makeOld(path.join(data, "followed"));
      const segments = fs.readdirSync(path.join(data, "followed"));
      for (const name of segments.filter((n) => n.startsWith("seg_"))) {
        const file = path.join(data, "followed", name, "docstore.bin");
        const bytes = fs.readFileSync(file);
        fs.writeFileSync(file, bytes.fill(0xff, bytes.length >> 1, (bytes.length >> 1) + 9));
      }
      const refused = run(dir, ["serve"]);
      expect(refused.code).toBe(1);
      expect(refused.err).toContain("`talonsearch sync followed --rebuild` makes it anew");
      expect(run(dir, ["sync", "followed", "--rebuild"]).code).toBe(0);
      await serve(async (log) => {
        await until(log, both("first", 4997));
      });
    } finally {
      pgCtl(pg, "-m", "immediate", "stop");
    }
  },
  90_000,
);

test("an old index whose log cannot be read keeps `serve` from none of the others", async () => {
  const dir = old("up-unreadable", "hurt", "whole");
  const log = path.join(dir, "data/hurt/l0.wal");
  fs.rmSync(log);
  fs.mkdirSync(log);
  const file = path.join(dir, "talonsearch.json");
  const port = await freePort();
  const settings = JSON.parse(fs.readFileSync(file, "utf8"));
  fs.writeFileSync(file, JSON.stringify({ ...settings, http: `127.0.0.1:${port}` }));
  let said = "";
  const server = spawn(BIN, ["serve"], { cwd: dir, stdio: ["ignore", "ignore", "pipe"] });
  server.stderr.on("data", (data: Buffer) => (said += String(data)));
  try {
    const client = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${port}` });
    await until(
      () => `whole: ${said}`,
      async () => (await answer(client, "whole")) === "70",
    );
    await until(
      () => `hurt: ${said}`,
      async () => (await answer(client, "hurt")) === "503 index_outdated",
    );
    expect(said).toContain("index 'hurt' cannot be searched");
  } finally {
    const gone = new Promise((done) => server.once("exit", done));
    server.kill();
    await gone;
  }
});

test("a server that only reads tries again until it can open the index", async () => {
  const dir = old("up-reader", "one");
  const one = path.join(dir, "data/one");
  const upgraded = path.join(dir, "upgraded");
  fs.cpSync(one, upgraded, { recursive: true });
  expect(run(dir, ["upgrade", "upgraded"]).code).toBe(0);
  await serving(dir, DAEMON, ["--data-dir", "data", "--read-only-live"], async (reader, log) => {
    expect(await answer(reader, "one")).toBe("503 index_outdated");
    // The writer has put its manifest in place, and has not opened the index yet.
    fs.rmSync(path.join(one, "state.shm"));
    for (const file of fs.readdirSync(upgraded).filter((name) => name !== "state.shm")) {
      if (file !== "manifest.json") {
        fs.cpSync(path.join(upgraded, file), path.join(one, file), { recursive: true });
      }
    }
    fs.cpSync(path.join(upgraded, "manifest.json"), path.join(one, "manifest.json"));
    await until(log, async () => log().includes("index 'one' cannot be opened yet"));
    await Bun.sleep(2500);
    // Said once, and not every second.
    expect(log().split("cannot be opened yet")).toHaveLength(2);
    expect(await answer(reader, "one")).toBe("503 index_outdated");
    fs.cpSync(path.join(upgraded, "state.shm"), path.join(one, "state.shm"));
    await until(log, async () => (await answer(reader, "one")) === "70");
  });
});

test("`upgrade` compares the settings as `serve` does", () => {
  const dir = old("up-settings", "one");
  const file = path.join(dir, "talonsearch.json");
  const settings = JSON.parse(fs.readFileSync(file, "utf8"));
  settings.indexes.one.language = "german";
  fs.writeFileSync(file, JSON.stringify(settings));
  const manifest = fs.readFileSync(path.join(dir, "data/one/manifest.json"));
  const refused = run(dir, ["upgrade", "one"]);
  expect([refused.code, refused.err]).toEqual([
    1,
    expect.stringContaining(
      "talonsearch: index `one` was built with a different setting `language`",
    ),
  ]);
  expect(fs.readFileSync(path.join(dir, "data/one/manifest.json"))).toEqual(manifest);
  // A folder has no config to compare with.
  expect(run(dir, ["upgrade", "data/one"]).json.indexes[0].upgraded).toBe(true);
});

test("`upgrade` does it by hand, for all indexes, some, or a folder", () => {
  const dir = old("up-command", "one", "two");
  const done = { documents: 71, from_format: 2, format: expect.any(Number), upgraded: true };
  expect(run(dir, ["upgrade", "two"]).json).toEqual({ indexes: [{ index: "two", ...done }] });
  const all = run(dir, ["upgrade"]);
  expect(all.json.indexes).toEqual([
    { index: "one", ...done },
    { ...done, index: "two", from_format: all.json.indexes[1].format, upgraded: false },
  ]);
  const folder = project("up-folder");
  fs.cpSync(OLD_INDEX, path.join(folder, "it's here"), { recursive: true });
  const refused = run(folder, ["upgrade", "nothing"]);
  expect(refused.code).toBe(1);
  expect(run(folder, ["upgrade", "it's here"]).json.indexes[0]).toMatchObject(done);

  // A damaged one stays, and the others are done all the same.
  const hurt = old("up-damaged", "one", "two");
  damage(path.join(hurt, "data/one"));
  const r = run(hurt, ["upgrade"]);
  expect([r.code, r.json.indexes.length]).toEqual([1, 1]);
  expect(r.err).toMatch(/index `one`: the index is damaged[^]*cannot be read: block \d+ of seg_2/);
  expect(run(hurt, ["export", "one"]).out.split("\n").length).toBeGreaterThan(50);
});

test("a damaged list for searches is named, and stops neither export nor upgrade", () => {
  const dir = project("up-lists", { data_dir: "data", indexes: { notes: {} } });
  fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"red mug"}\n{"id":2,"title":"cup"}');
  expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
  const index = path.join(dir, "data/notes");
  const segment = fs.readdirSync(index).find((name) => name.startsWith("seg_"))!;
  fs.rmSync(path.join(index, segment, "roaring.bin"));
  const named = `damaged in ${segment}: roaring.bin; no document is missing by that`;
  const exported = run(dir, ["export", "notes", "b.jsonl"]);
  expect([exported.code, exported.json.documents]).toEqual([0, 2]);
  expect(exported.err).toContain(named);
});

test("a backup that an earlier version made is built again when it is restored", () => {
  const dir = old("up-restore", "one");
  const refused = run(dir, ["backup", "saved"]);
  expect([refused.code, refused.err]).toEqual([
    1,
    expect.stringMatching(/`talonsearch upgrade '\S*data\/one'` builds it again/),
  ]);
  expect(run(dir, ["upgrade"]).code).toBe(0);
  expect(run(dir, ["backup", "saved"]).json.backups[0].documents).toBe(71);
  // In the form in which that version has saved its own index.
  const sha256 = (data: string | Uint8Array) =>
    new Bun.CryptoHasher("sha256").update(data).digest("hex");
  const files: Record<string, { size: number; sha256: string }> = {};
  for (const name of (fs.readdirSync(OLD_INDEX, { recursive: true }) as string[]).toSorted()) {
    const file = path.join(OLD_INDEX, name);
    if (fs.statSync(file).isFile() && !["state.shm", "writer.lock"].includes(name)) {
      const bytes = fs.readFileSync(file);
      files[name] = { size: bytes.length, sha256: sha256(bytes) };
      const place = path.join(dir, "saved/files", sha256(bytes).slice(0, 2));
      fs.mkdirSync(place, { recursive: true });
      fs.writeFileSync(path.join(place, sha256(bytes)), bytes);
    }
  }
  const at = "2099-01-01T00-00-00.000Z";
  const backup = { index: "one", at, documents: 71, generation: 4, version: "0", files };
  const list = { format: 1, sha256: sha256(JSON.stringify(backup)), backup };
  fs.writeFileSync(path.join(dir, `saved/indexes/one/${at}.json`), JSON.stringify(list));
  const back = run(dir, ["restore", "one", "saved", "--force"]);
  expect([back.code, back.err]).toEqual([0, expect.stringContaining("was built again in")]);
  expect(run(dir, ["search", "one", "creme jose"]).json.total_hits).toBe(70);
});

test("the end of a log that a power loss has spoiled is left out, and said", () => {
  // The last change is there in full length, but not as it was written.
  const spoil = (index: string): void => {
    const log = fs.readFileSync(path.join(index, "l0.wal"));
    let last = 0;
    for (let at = 0; at < log.length; at += 9 + log.readUInt32LE(at)) {
      last = at;
    }
    log.writeUInt8(log.readUInt8(log.length - 5) ^ 1, log.length - 5);
    fs.writeFileSync(path.join(index, "l0.wal"), log);
    const state = fs.readFileSync(path.join(index, "state.shm"));
    state.writeBigUInt64LE(BigInt(last), 16);
    fs.writeFileSync(path.join(index, "state.shm"), state);
  };
  const dir = old("up-spoiled", "one");
  spoil(path.join(dir, "data/one"));
  const upgraded = run(dir, ["upgrade", "one"]);
  expect([upgraded.code, upgraded.json.indexes[0].documents]).toEqual([0, 70]);
  expect(upgraded.err).toMatch(/the last \d+ bytes of \S*l0\.wal are left out/);
  // As when an index of this version is opened.
  const now = project("up-spoiled-now", { data_dir: "data", indexes: { notes: {} } });
  for (const id of [1, 2, 3]) {
    fs.writeFileSync(path.join(now, "a.jsonl"), JSON.stringify({ id, title: "mug" }));
    expect(run(now, ["import", "notes", "a.jsonl"]).code).toBe(0);
  }
  spoil(path.join(now, "data/notes"));
  const opened = run(now, ["import", "notes", "a.jsonl"]);
  expect(opened.err).toMatch(/the last \d+ bytes of \S*l0\.wal are left out/);
});

test("a program gets an error with the name of the function, which does it", () => {
  const dir = path.join(old("up-library", "one"), "data/one");
  expect(() => TalonNativeIndex.open(dir)).toThrow(/has format 2.*`upgrade` in the library/);
  expect(() => TalonNativeIndex.openReadOnlyLive(dir)).toThrow("has format 2");
  for (let i = 0; i < 2; i++) {
    const index = TalonNativeIndex.upgrade(dir);
    expect(index.search("creme jose", { limit: 1, need_exact_total: true }).total_hits).toBe(70);
    index.close();
  }
  TalonNativeIndex.open(dir).close();
});

test("killed at any time, it leaves all documents, and the next one ends it", async () => {
  const dir = project("up-killed", { data_dir: "data", indexes: { notes: {} } });
  const docs = Array.from({ length: 60_000 }, (_, i) =>
    JSON.stringify({ id: i + 1, title: `note ${i}`, body: `the text of ${i * 7919} and more` }),
  );
  fs.writeFileSync(path.join(dir, "a.jsonl"), docs.join("\n"));
  expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
  fs.writeFileSync(path.join(dir, "b.jsonl"), docs.slice(0, 3).join("\n"));
  expect(run(dir, ["import", "notes", "b.jsonl"]).code).toBe(0);
  const index = path.join(dir, "data/notes");
  makeOld(index);
  const start = Date.now();
  fs.cpSync(index, path.join(dir, "whole"), { recursive: true });
  expect(run(dir, ["upgrade", "whole"]).json.indexes[0].upgraded).toBe(true);
  const took = Date.now() - start;
  const want = run(dir, ["export", "notes", "want.jsonl"]).json.documents;
  expect(want).toBe(60_000);

  let killed = 0;
  for (let n = 0; n < 24; n++) {
    if (n % 2 === 1) {
      // As after a power loss: others were told of less of the log than there is.
      const state = fs.readFileSync(path.join(index, "state.shm"));
      fs.writeFileSync(path.join(index, "state.shm"), state.fill(0, 16, 24));
    }
    const upgrade = spawn(BIN, ["upgrade", "notes"], { cwd: dir, stdio: "ignore" });
    const end = new Promise<NodeJS.Signals | null>((done) =>
      upgrade.once("exit", (_, signal) => done(signal)),
    );
    await Bun.sleep((took * (n + 1)) / 24);
    upgrade.kill("SIGKILL");
    killed += Number((await end) !== null);
    expect(run(dir, ["export", "notes", "has.jsonl", "--force"]).json.documents).toBe(want);
    if (run(dir, ["search", "notes", "note"]).code === 0) {
      makeOld(index);
    }
  }
  expect(killed).toBeGreaterThan(3);
  expect(run(dir, ["upgrade", "notes"]).json.indexes[0]).toMatchObject({ documents: want });
  // Nothing is left of those that were stopped.
  const segments = fs.readdirSync(index).filter((name) => name.startsWith("seg_"));
  expect(segments).toHaveLength(1);
  const sorted = (file: string) =>
    fs.readFileSync(path.join(dir, file), "utf8").trim().split("\n").toSorted();
  expect(run(dir, ["export", "notes", "has.jsonl", "--force"]).code).toBe(0);
  expect(sorted("has.jsonl")).toEqual(sorted("want.jsonl"));
}, 120_000);

test("two at once: one does it, and the other finds it done or in use", async () => {
  const dir = old("up-twice", "one");
  const both = await Promise.all(
    [1, 2, 3].map(
      () =>
        new Promise<number | null>((done) =>
          spawn(BIN, ["upgrade", "data/one"], { cwd: dir, stdio: "ignore" }).once("exit", done),
        ),
    ),
  );
  expect(both).toContain(0);
  expect(run(dir, ["search", "one", "creme jose"]).json.total_hits).toBe(70);
});

test.skipIf(spawnSync("python3", ["--version"]).status !== 0)("the Python client has it", () => {
  const dir = path.join(old("up-python", "one"), "data/one");
  const code = `
import sys
from talonsearch import TalonNativeIndex
try:
    TalonNativeIndex.open(sys.argv[1])
    raise SystemExit("opened")
except RuntimeError as e:
    assert "upgrade" in str(e), e
with TalonNativeIndex.upgrade(sys.argv[1]) as index:
    print(index.search("creme jose", need_exact_total=True)["total_hits"])
`;
  const r = spawnSync("python3", ["-c", code, dir], {
    encoding: "utf8",
    env: {
      ...process.env,
      PYTHONPATH: path.resolve(import.meta.dir, "../../python/src"),
    },
  });
  expect([r.stderr, r.stdout]).toEqual(["", "70\n"]);
});
