// Tests the `talonsearch` command. The PostgreSQL tests run when TALONSEARCH_TEST_PG_BIN names an
// installation or Debian's packages put version 17 or later in /usr/lib/postgresql; the MariaDB tests run when
// TALONSEARCH_TEST_MARIADB_DIR names one. Each starts its own throwaway server.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { TalonHttpClient } from "../src/http.ts";
import type { Settings } from "./fake-s3.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "../../..");
const exe = process.platform === "win32" ? ".exe" : "";
const BIN = path.join(REPO_ROOT, `target/release/talonsearch${exe}`);
const PG_BIN = process.env["TALONSEARCH_TEST_PG_BIN"] ?? debianPgBin();
const MARIADB_DIR = process.env["TALONSEARCH_TEST_MARIADB_DIR"];

/** The newest server Debian's or Ubuntu's packages installed; the failover tests need version 17. */
function debianPgBin(): string | undefined {
  const base = "/usr/lib/postgresql";
  if (!fs.existsSync(base)) {
    return undefined;
  }
  return fs
    .readdirSync(base)
    .filter((version) => Number(version) >= 17)
    .toSorted((a, b) => Number(b) - Number(a))
    .map((version) => path.join(base, version, "bin"))
    .find((dir) => fs.existsSync(path.join(dir, "initdb")));
}

if (!PG_BIN) {
  const notice = "PostgreSQL tests (no PostgreSQL 17 or later; set TALONSEARCH_TEST_PG_BIN)";
  if (process.env["CI"] === "true") {
    throw new Error(`cannot run the ${notice}`);
  }
  console.warn(`SKIPPED: ${notice}`);
}

let tmpDir = "";

beforeAll(() => {
  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_cli_test_"));
});
afterAll(() => {
  fs.rmSync(tmpDir, { recursive: true, force: true });
});

function project(name: string, config?: unknown): string {
  const dir = path.join(tmpDir, name);
  fs.mkdirSync(dir, { recursive: true });
  if (config) {
    fs.writeFileSync(path.join(dir, "talonsearch.json"), JSON.stringify(config));
  }
  return dir;
}

function run(cwd: string, args: string[], env: Record<string, string> = {}, input = "") {
  const r = spawnSync(BIN, args, {
    cwd,
    input,
    encoding: "utf8",
    env: { ...process.env, DATABASE_URL: "", ...env },
  });
  return {
    code: r.status,
    err: r.stderr,
    out: r.stdout,
    json: r.stdout.startsWith("{") ? JSON.parse(r.stdout) : undefined,
  };
}

/** Counts up from a random start, so that no port is given twice in a run. */
let lastPort = 20_000 + Math.floor(Math.random() * 11_000);

/** Below the ports that systems hand out by themselves, so that nothing takes one while its server
 * restarts. */
async function freePort(): Promise<number> {
  const port = ++lastPort;
  const free = await new Promise<boolean>((resolve, reject) => {
    const s = net.createServer().once("error", (e: NodeJS.ErrnoException) => {
      if (e.code === "EADDRINUSE") {
        resolve(false);
      } else {
        reject(e);
      }
    });
    s.listen(port, "127.0.0.1", () => s.close(() => resolve(true)));
  });
  return free ? port : freePort();
}

/** Asks `fn` again until it has something. `null` counts as nothing, as it is what the `exitCode` and
 * `signalCode` of a running process are. */
async function until<T>(
  label: string | (() => string),
  fn: () => Promise<T | undefined | null | false>,
  seconds = 20,
): Promise<T> {
  const deadline = Date.now() + seconds * 1000;
  for (;;) {
    const v = await fn().catch(() => undefined);
    if (v !== undefined && v !== null && v !== false) {
      return v;
    }
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${typeof label === "string" ? label : label()}`);
    }
    await Bun.sleep(25);
  }
}

describe("backup and restore", () => {
  const config = {
    data_dir: "data",
    http: "none",
    http_unix: "s.sock",
    indexes: { notes: { stemmer: "none" }, other: {} },
  };
  const rows = (from: number, to: number, word: string): string =>
    Array.from({ length: to - from }, (_, i) =>
      JSON.stringify({ id: from + i, title: `${word} ${from + i}`, body: "text" }),
    ).join("\n");
  const total = (dir: string, query: string): number =>
    run(dir, ["search", "notes", query]).json.total_hits;
  const storedFiles = (dir: string): string[] =>
    fs
      .readdirSync(path.join(dir, "saved/files"), { recursive: true, withFileTypes: true })
      .filter((e) => e.isFile())
      .map((e) => path.join(e.parentPath, e.name));

  test("saves an index that is served, only new files the next time, and restores each", async () => {
    const dir = project("backup-live", config);
    fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 60_001, "first"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    const server = spawn(BIN, ["serve"], { cwd: dir, stdio: "ignore" });
    try {
      const client = new TalonHttpClient({
        baseUrl: "http://localhost",
        unix: path.join(dir, "s.sock"),
      });
      const deadline = Date.now() + 10_000;
      while (!(await client.health().catch(() => false)) && Date.now() < deadline) {
        await Bun.sleep(20);
      }
      const one = run(dir, ["backup", "saved", "notes"]);
      expect(one.err).toBe("");
      expect(one.json.backups[0]).toMatchObject({ index: "notes", documents: 60_000 });
      expect(one.json.backups[0].new_bytes).toBe(one.json.backups[0].stored_bytes);
      expect(one.json.backups[0].stored_bytes).toBeLessThan(one.json.backups[0].bytes * 0.9);

      await client.upsert("notes", [{ id: 70_000, title: "second", body: "text" }]);
      await client.delete("notes", [1, 2]);
      const two = run(dir, ["backup", "saved", "notes"]);
      expect(two.json.backups[0].documents).toBe(59_999);
      expect(two.json.backups[0].new_bytes).toBeLessThan(5_000);

      const busy = run(dir, ["restore", "notes", "saved", "--force"]);
      expect([busy.code, busy.err]).toEqual([1, expect.stringContaining("already open")]);
    } finally {
      const gone = new Promise((done) => server.once("exit", done));
      server.kill();
      await gone;
    }
    const list = run(dir, ["list-backups", "saved"]).json.backups;
    expect(list.map((b: { documents: number }) => b.documents)).toEqual([60_000, 59_999]);

    expect(run(dir, ["restore", "notes", "saved"]).err).toContain("--force");
    const off = run(dir, ["restore", "notes", "saved", "--force=false", "--at", list[0].at]);
    expect([off.code, off.err]).toEqual([1, expect.stringContaining("--force takes no value")]);
    expect(total(dir, "second")).toBe(1);
    expect(run(dir, ["restore", "notes", "saved", "--force", "--at", list[0].at]).code).toBe(0);
    expect([total(dir, "first"), total(dir, "second")]).toEqual([60_000, 0]);
    fs.rmSync(path.join(dir, "data"), { recursive: true });
    expect(run(dir, ["restore", "notes", "saved"]).json).toMatchObject({ documents: 59_999 });
    expect([total(dir, "first"), total(dir, "second")]).toEqual([59_998, 1]);
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    expect(fs.readdirSync(path.join(dir, "data")).toSorted()).toEqual([".notes.lock", "notes"]);
  }, 60_000);

  test("keeps the index when any file of the backup is damaged or missing", () => {
    const dir = project("backup-damaged", config);
    fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 500, "good"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    expect(run(dir, ["backup", "saved", "notes"]).code).toBe(0);
    fs.writeFileSync(path.join(dir, "b.jsonl"), rows(1000, 1010, "newer"));
    expect(run(dir, ["import", "notes", "b.jsonl"]).code).toBe(0);
    for (const file of storedFiles(dir)) {
      const good = fs.readFileSync(file);
      if (good.length > 0) {
        const bad = Buffer.from(good);
        bad[bad.length >> 1]! ^= 1;
        fs.writeFileSync(file, bad);
        expect(run(dir, ["restore", "notes", "saved", "--force"]).err).toContain("is damaged");
      }
      fs.rmSync(file);
      expect(run(dir, ["restore", "notes", "saved", "--force"]).err).toContain("the backup lacks");
      fs.writeFileSync(file, good);
      expect(total(dir, "newer")).toBe(10);
    }
    expect(run(dir, ["restore", "notes", "saved", "--force"]).code).toBe(0);
    expect([total(dir, "good"), total(dir, "newer")]).toEqual([499, 0]);
  }, 60_000);

  test("keeps the newest backups, and the files that any backup still needs", () => {
    const dir = project("backup-keep", config);
    for (const [i, word] of ["one", "two", "three"].entries()) {
      fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 200 + i, word));
      expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
      expect(run(dir, ["backup", "saved", "notes"]).code).toBe(0);
    }
    const others = ["files/notes.txt", "files/ab/mine", "indexes/notes/mine.json"];
    fs.mkdirSync(path.join(dir, "saved/files/ab"), { recursive: true });
    for (const name of others) {
      fs.writeFileSync(path.join(dir, "saved", name), "mine");
    }
    const before = storedFiles(dir).length;
    const r = run(dir, ["backup", "saved", "notes", "--keep", "1"]);
    expect(r.json.backups[0].deleted_backups).toBe(3);
    expect(storedFiles(dir).length).toBeLessThan(before);
    expect(others.every((name) => fs.existsSync(path.join(dir, "saved", name)))).toBe(true);
    expect(run(dir, ["restore", "notes", "saved", "--force"]).code).toBe(0);
    expect([total(dir, "three"), total(dir, "one")]).toEqual([201, 0]);
  }, 60_000);

  test("deletes no backup of an index that has no documents", () => {
    const dir = project("backup-empty", config);
    fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 5, "good"));
    fs.writeFileSync(path.join(dir, "none.jsonl"), "");
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    expect(run(dir, ["backup", "saved", "notes"]).code).toBe(0);
    // As on a server that lost its disk and has started again.
    fs.rmSync(path.join(dir, "data"), { recursive: true });
    const none = ["import", "notes", "none.jsonl", "--replace", "--allow-empty"];
    expect(run(dir, none).code).toBe(0);
    const before = storedFiles(dir);
    const empty = run(dir, ["backup", "saved", "notes", "--keep", "1"]);
    expect(empty.json.backups[0]).toMatchObject({ documents: 0, deleted_backups: 0 });
    expect([empty.code, empty.err]).toEqual([
      0,
      expect.stringContaining("`notes` has no documents, so --keep deleted none of its backups"),
    ]);
    expect(storedFiles(dir)).toEqual(expect.arrayContaining(before));
    const list = run(dir, ["list-backups", "saved"]).json.backups;
    expect(list.map((b: { documents: number }) => b.documents)).toEqual([4, 0]);
    expect(run(dir, ["restore", "notes", "saved", "--force", "--at", list[0].at]).code).toBe(0);
    expect(total(dir, "good")).toBe(4);
    // The empty one does not count as one of the two.
    const deleted = ["2", "1"].map((n) => {
      const full = run(dir, ["backup", "saved", "notes", "--keep", n]);
      return [full.json.backups[0].deleted_backups, full.err];
    });
    expect(deleted).toEqual([
      [0, ""],
      [3, ""],
    ]);
  }, 60_000);

  test("says what is wrong", () => {
    const dir = project("backup-errors", config);
    fs.mkdirSync(path.join(dir, "saved"));
    expect(run(dir, ["backup", "saved", "notes"]).err).toContain("has not been built yet");
    expect(run(dir, ["restore", "notes", "saved"]).err).toContain("no backup of `notes`");
    expect(run(dir, ["backup", "gs://bucket"]).err).toContain("`gs://` is not supported");
    expect(run(dir, ["backup"]).err).toContain("usage:");
    expect(run(dir, ["backup", "data/saved", "notes"]).err).toContain("has not been built yet");
    fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 5, "word"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    fs.mkdirSync(path.join(dir, "photos"));
    fs.writeFileSync(path.join(dir, "photos/new"), "mine");
    expect(run(dir, ["backup", "photos", "notes"]).err).toContain("has other files in it");
    expect(fs.readFileSync(path.join(dir, "photos/new"), "utf8")).toBe("mine");
    expect(run(dir, ["backup", "data/saved", "notes"]).err).toContain("inside `data_dir`");
    expect(fs.existsSync(path.join(dir, "data/saved"))).toBe(false);
    // The index that has nothing yet does not keep the other from being saved.
    const some = run(dir, ["backup", "saved"]);
    expect([some.code, some.json.backups.length]).toEqual([1, 1]);
    expect(some.err).toContain("index `other`: it has not been built yet");
    const known = run(dir, ["backup", "saved", "gone", "notes"]);
    expect([known.code, known.json.backups.length]).toEqual([1, 1]);
    expect(known.err).toContain("gone");
    expect(run(dir, ["backup", "saved", "notes", "--keep", "1"]).code).toBe(0);
    for (const at of ["", "yesterday", "2026-13-01", "2026"]) {
      const r = run(dir, ["restore", "notes", "saved", "--force", "--at", at]);
      expect(r.err).toContain("`--at` must look like");
    }
    expect(run(dir, ["restore", "notes", "saved", "--force", "--at", "2020-01-01"]).err).toContain(
      "the first backup of `notes` is from",
    );

    for (const [words, why] of [
      [["missing"], "cannot read missing"],
      [["missing", "notes"], "cannot read missing"],
      [["a.jsonl"], "cannot read a.jsonl"],
      [["a.jsonl", "notes"], "cannot read a.jsonl"],
      [["saved", "../notes"], "is not the name of an index"],
      [["saved", dir], "is not the name of an index"],
    ] as const) {
      const r = run(dir, ["list-backups", ...words]);
      expect([r.code, r.err]).toEqual([1, expect.stringContaining(why)]);
    }

    const lists = path.join(dir, "saved/indexes/notes");
    const [name] = fs.readdirSync(lists) as [string];
    const good = fs.readFileSync(path.join(lists, name), "utf8");
    const refused = (file: string, text: string, why: string): void => {
      fs.writeFileSync(path.join(lists, file), text);
      expect(run(dir, ["restore", "notes", "saved", "--force"]).err).toContain(why);
      expect(run(dir, ["list-backups", "saved"]).json.backups.at(-1).error).toContain(why);
    };
    refused(name, good.replace('"format":1', '"format":2'), "later version");
    refused(name, good.replace('"documents":4', '"documents":5'), "it is damaged");
    refused(name, good.slice(0, -9), "not a usable backup");
    fs.writeFileSync(path.join(lists, name), good);
    refused("2099-01-01T00-00-00Z.json", good, "it is the one of `notes` from");
    fs.rmSync(path.join(lists, "2099-01-01T00-00-00Z.json"));
    const list = JSON.parse(good);
    list.backup.files = { "../../evil": list.backup.files["l0.wal"], ...list.backup.files };
    list.sha256 = new Bun.CryptoHasher("sha256").update(JSON.stringify(list.backup)).digest("hex");
    refused(name, JSON.stringify(list), "it names the file");
    for (const more of [-1, 1]) {
      const lie = JSON.parse(good);
      const [file, entry] = Object.entries<{ size: number; packed?: number }>(
        lie.backup.files,
      ).find(([, f]) => f.packed !== undefined)!;
      entry.size += more;
      lie.sha256 = new Bun.CryptoHasher("sha256").update(JSON.stringify(lie.backup)).digest("hex");
      fs.writeFileSync(path.join(lists, name), JSON.stringify(lie));
      expect(run(dir, ["restore", "notes", "saved", "--force"]).err).toContain(
        `${file} is damaged in the backup`,
      );
    }
    expect(total(dir, "word")).toBe(4);
  }, 60_000);

  test("takes an index with a dash in front after --", () => {
    const dir = project("backup-dash", { ...config, indexes: { "-old": {} } });
    fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 5, "word"));
    expect(run(dir, ["import", "--", "-old", "a.jsonl"]).code).toBe(0);
    expect(run(dir, ["backup", "saved", "--", "-old"]).json.backups[0].documents).toBe(4);
    expect(run(dir, ["restore", "--force", "--", "-old", "saved"]).json.documents).toBe(4);
    expect(run(dir, ["restore", "-old", "saved"]).err).toContain("unknown option -old");
  });

  test("packs the files that shrink, and takes what any zstd has packed", () => {
    const dir = project("backup-packed", config);
    const lines = Array.from({ length: 120_000 }, (_, i) => {
      const words = Array.from({ length: 75 }, (_, k) => `w${(i * (k + 7)) % 5003}`);
      return JSON.stringify({ id: i + 1, title: `good ${i}`, body: words.join(" ") });
    });
    fs.writeFileSync(path.join(dir, "a.jsonl"), lines.join("\n"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    const one = run(dir, ["backup", "saved", "notes"]).json.backups[0];
    const lists = path.join(dir, "saved/indexes/notes");
    const listed = (at: string): Listed => {
      const list = JSON.parse(fs.readFileSync(path.join(lists, `${at}.json`), "utf8"));
      return list.backup.files;
    };
    type Listed = Record<string, { size: number; sha256: string; packed?: number }>;
    const files = Object.entries(listed(one.at));
    const isPacked = new Set(files.map(([, f]) => f.packed !== undefined));
    expect([isPacked.has(true), isPacked.has(false)]).toEqual([true, true]);
    // Larger than one frame.
    expect(files.some(([, f]) => f.packed && f.size > 4 << 20)).toBe(true);
    expect(files.find(([name]) => name === "l0.wal")![1]).toMatchObject({ size: 0 });
    const read = (f: Listed[string]): { file: string; data: Buffer; raw: Uint8Array } => {
      const name = f.sha256 + (f.packed === undefined ? "" : ".zst");
      const file = path.join(dir, "saved/files", f.sha256.slice(0, 2), name);
      const data = fs.readFileSync(file);
      return { file, data, raw: f.packed === undefined ? data : Bun.zstdDecompressSync(data) };
    };
    let total = 0;
    for (const [name, f] of files) {
      const { data, raw } = read(f);
      const original = fs.readFileSync(path.join(dir, "data/notes", name));
      expect([name, original.equals(raw), f.size]).toEqual([name, true, raw.length]);
      expect([name, f.packed ?? f.size]).toEqual([name, data.length]);
      if (f.packed !== undefined) {
        expect(f.packed).toBeLessThanOrEqual(f.size * 0.9);
      }
      total += data.length;
    }
    expect(one).toMatchObject({
      stored_bytes: total,
      bytes: files.reduce((s, [, f]) => s + f.size, 0),
    });

    // Each packed again by another zstd, in one frame. A very small one can keep its size.
    let others = 0;
    for (const [, f] of files.filter(([, f]) => f.packed !== undefined)) {
      const { file, raw } = read(f);
      const packed = Bun.zstdCompressSync(raw, { level: 1 });
      others += Number(packed.length !== f.packed);
      fs.writeFileSync(file, packed);
    }
    expect(others).toBeGreaterThan(5);
    const restored = run(dir, ["restore", "notes", "saved", "--force"]);
    expect([restored.code, restored.json?.documents]).toEqual([0, 120_000]);
    const count = storedFiles(dir).length;
    const two = run(dir, ["backup", "saved", "notes"]).json.backups[0];
    expect([two.new_bytes < 5000, two.bytes === one.bytes]).toEqual([true, true]);
    expect(two.stored_bytes).not.toBe(one.stored_bytes);
    expect(storedFiles(dir).length).toBe(count);

    // One that is gone comes back in the form that earlier backups name, also when that is not packed.
    const last = path.join(lists, `${two.at}.json`);
    const list = JSON.parse(fs.readFileSync(last, "utf8"));
    const [name, gone] = Object.entries<Listed[string]>(list.backup.files).find(
      ([, f]) => f.packed !== undefined,
    )!;
    fs.rmSync(read(gone).file);
    delete gone.packed;
    list.sha256 = new Bun.CryptoHasher("sha256").update(JSON.stringify(list.backup)).digest("hex");
    fs.writeFileSync(last, JSON.stringify(list));
    const three = run(dir, ["backup", "saved", "notes"]).json.backups[0];
    expect([three.new_bytes, listed(three.at)[name]]).toEqual([gone.size, gone]);
    expect(run(dir, ["restore", "notes", "saved", "--force", "--at", two.at]).code).toBe(0);
  }, 60_000);

  test("reads stored files again after a day, and replaces a damaged one", () => {
    const dir = project("backup-repair", config);
    fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 30_000, "good"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    expect(run(dir, ["backup", "saved", "notes"]).code).toBe(0);
    const old = new Date(Date.now() - 48 * 3600_000);
    const [file] = storedFiles(dir).toSorted(
      (a, b) => fs.statSync(b).size - fs.statSync(a).size,
    ) as [string];
    const bad = fs.readFileSync(file);
    bad[9]! ^= 1;
    fs.writeFileSync(file, bad);
    fs.utimesSync(file, old, old);
    const again = run(dir, ["backup", "saved", "notes"]);
    expect(again.err).toBe("");
    expect(again.json.backups[0].new_bytes).toBe(bad.length);
    expect(run(dir, ["restore", "notes", "saved", "--force"]).code).toBe(0);
    expect(total(dir, "good")).toBe(29_999);
  }, 60_000);

  test("restores over a damaged index with --force, and only with the settings it had", () => {
    const dir = project("backup-over", config);
    fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 300, "good"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    expect(run(dir, ["backup", "saved", "notes"]).code).toBe(0);
    if (process.platform !== "win32") {
      const modes = ["saved", "saved/files", "saved/talonsearch-backups"].map(
        (name) => fs.statSync(path.join(dir, name)).mode & 0o777,
      );
      expect([...modes, fs.statSync(storedFiles(dir)[0]!).mode & 0o777]).toEqual([
        0o700, 0o700, 0o600, 0o600,
      ]);
    }
    if (process.platform !== "win32") {
      const index = path.join(dir, "data/notes");
      const restored = (...force: string[]): string => {
        const r = run(dir, ["restore", "notes", "saved", ...force]);
        expect([r.code, fs.statSync(index).mode & 0o777]).toEqual([0, 0o700]);
        return r.err;
      };
      fs.chmodSync(index, 0o755);
      expect(restored("--force")).toContain("only you can read");
      expect(restored("--force")).toBe("");
      fs.rmSync(index, { recursive: true });
      expect(restored()).toBe("");
      fs.rmSync(index, { recursive: true });
      fs.mkdirSync(index, { mode: 0o755 });
      expect(restored()).toBe("");
    }
    const save = (stemmer: string): void =>
      fs.writeFileSync(
        path.join(dir, "talonsearch.json"),
        JSON.stringify({ ...config, indexes: { notes: { stemmer } } }),
      );
    save("english");
    expect(run(dir, ["restore", "notes", "saved", "--force"]).err).toContain(
      "made with a different stemmer",
    );
    save("none");
    expect(total(dir, "good")).toBe(299);
    // A log that lost its end is not saved as if it were whole.
    fs.writeFileSync(path.join(dir, "b.jsonl"), rows(1000, 1005, "newer"));
    expect(run(dir, ["import", "notes", "b.jsonl"]).code).toBe(0);
    const log = path.join(dir, "data/notes/l0.wal");
    fs.truncateSync(log, fs.statSync(log).size - 20);
    expect(run(dir, ["backup", "saved", "notes"]).err).toContain("l0.wal is damaged");
    // Not even when something follows what was saved.
    fs.appendFileSync(log, "x".repeat(40));
    expect(run(dir, ["backup", "saved", "notes"]).err).toContain("l0.wal is damaged");
    const mine = path.join(dir, "data/notes/seg_90");
    fs.mkdirSync(mine);
    fs.writeFileSync(path.join(mine, "notes.txt"), "mine");
    expect(run(dir, ["restore", "notes", "saved", "--force"]).err).toContain(
      `${path.join("seg_90", "notes.txt")} is not part of a TalonSearch index`,
    );
    fs.renameSync(path.join(mine, "notes.txt"), path.join(mine, "kept"));
    fs.mkdirSync(path.join(mine, "meta.json"));
    fs.renameSync(path.join(mine, "kept"), path.join(mine, "meta.json", "notes.txt"));
    expect(run(dir, ["restore", "notes", "saved", "--force"]).err).toContain(
      "meta.json is not part",
    );
    fs.rmSync(path.join(mine, "meta.json"), { recursive: true });
    fs.writeFileSync(path.join(mine, "meta.json"), "mine");
    expect(run(dir, ["restore", "notes", "saved", "--force"]).err).toContain("seg_90 is not part");
    expect(fs.readFileSync(path.join(mine, "meta.json"), "utf8")).toBe("mine");
    fs.rmSync(mine, { recursive: true });
    fs.rmSync(path.join(dir, "data/notes/manifest.json"));
    expect(run(dir, ["restore", "notes", "saved"]).err).toContain("--force");
    fs.writeFileSync(path.join(dir, "data/notes/manifest.json"), "{");
    expect(run(dir, ["restore", "notes", "saved", "--force"]).code).toBe(0);
    expect(total(dir, "good")).toBe(299);
  }, 60_000);
});

describe("a store in a bucket", () => {
  const place = "a b+é&'(1)/%2F~";
  const settings: Settings = {
    id: "TESTID0000000EXAMPLE",
    secret: "Hush/Hush+0123456789",
    token: "Token+/0123456789==",
    region: "here-1",
    bucket: "my.bucket",
    objects: {},
    page: 2,
    ahead: 0,
  };
  let dir = "";
  let server: ChildProcess;
  let endpoint = "";

  /** Changes the service and returns what has been requested since the last time. */
  const set = async (change: Partial<Settings>): Promise<string[]> => {
    const r = await fetch(`${endpoint}/set`, { method: "POST", body: JSON.stringify(change) });
    return JSON.parse(await r.text());
  };
  const awsEnv = () => ({
    AWS_ACCESS_KEY_ID: settings.id,
    AWS_SECRET_ACCESS_KEY: settings.secret,
    AWS_SESSION_TOKEN: settings.token!,
    AWS_ENDPOINT_URL: endpoint,
    AWS_ENDPOINT_URL_S3: "",
    AWS_CA_BUNDLE: "",
    AWS_REGION: "",
    AWS_DEFAULT_REGION: "",
  });
  const list = (words: string[] = [], env = {}, at = `s3://my.bucket/${place}?region=here-1`) => {
    const r = run(dir, ["list-backups", at, ...words], { ...awsEnv(), ...env });
    const said = r.err + JSON.stringify(r.json);
    // Not in the assertion, which would print them.
    const leaks = [/TESTID/, /Hush/, /Token\+/, /[0-9a-f]{64}/].filter((secret) =>
      secret.test(said),
    );
    expect(leaks.length).toBe(0);
    return r;
  };

  beforeAll(async () => {
    dir = project("bucket", { data_dir: "data", indexes: { notes: {}, "-Other_1": {} } });
    fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"word"}');
    for (const name of ["notes", "-Other_1"]) {
      expect(run(dir, ["import", "--", name, "a.jsonl"]).code).toBe(0);
    }
    for (let i = 0; i < 3; i++) {
      if (i === 2) {
        const more = Array.from(
          { length: 30_000 },
          (_, id) => `{"id":${id + 2},"title":"more ${id}"}`,
        );
        fs.writeFileSync(path.join(dir, "b.jsonl"), more.join("\n"));
        expect(run(dir, ["import", "notes", "b.jsonl"]).code).toBe(0);
      }
      expect(run(dir, ["backup", "saved"]).code).toBe(0);
    }
    fs.writeFileSync(path.join(dir, "saved/indexes/notes/2020-01-01T00-00-00Z.json"), "{}");
    const saved = path.join(dir, "saved");
    for (const e of fs.readdirSync(saved, { recursive: true, withFileTypes: true })) {
      if (e.isFile()) {
        const file = path.join(e.parentPath, e.name);
        const key = `${place}/${path.relative(saved, file).replaceAll("\\", "/")}`;
        settings.objects[key] = fs.readFileSync(file).toString("base64");
      }
    }
    // What other tools leave, and a store beside this one.
    for (const key of ["indexes/", "indexes/notes/", "indexes/notes/<&>.json", "indexes/a.txt"]) {
      settings.objects[`${place}/${key}`] = "";
    }
    settings.objects[`${place}2/indexes/wrong/2020-01-01T00-00-00Z.json`] = "";
    server = spawn(process.execPath, [
      path.join(import.meta.dir, "fake-s3.ts"),
      JSON.stringify({ ...settings, objects: {} }),
    ]);
    const port = await new Promise((done) => server.stdout!.once("data", (d) => done(String(d))));
    endpoint = `http://127.0.0.1:${String(port).trim()}`;
    // Too much for an argument.
    await set({ objects: settings.objects });
  }, 30_000);
  afterAll(() => {
    server.kill();
  });

  test("lists what the same store in a directory lists, page by page", async () => {
    const same = (words: string[]): void => {
      const [bucket, local] = [list(words), run(dir, ["list-backups", "saved", ...words])];
      const text = JSON.stringify(local.json).replaceAll("saved/", `s3://my.bucket/${place}/`);
      expect([bucket.code, bucket.err, JSON.stringify(bucket.json)]).toEqual([0, "", text]);
    };
    same([]);
    const seen = await set({});
    expect(seen.filter((url) => url.includes("continuation-token")).length).toBeGreaterThan(3);
    expect(seen.filter((url) => url.includes("/files/"))).toEqual([]);
    same(["notes"]);
    same(["--", "-Other_1", "none"]);
    expect(list([], { AWS_REGION: "here-1" }, `s3://my.bucket/${place}/`).json.backups.length).toBe(
      7,
    );
    // One that was deleted after it was listed, and one with a long name where none may be.
    const at = `${place}/indexes/notes/2020-01-01T00-00-00Z.json`;
    for (const [object, why] of [
      [null, "answered 404 NoSuchKey"],
      [btoa(`{"format":1,"sha256":"","${"x".repeat(9999)}":1}`), "unknown field `xxx"],
    ] as const) {
      await set({ objects: { ...settings.objects, [at]: object } });
      const { backups } = list(["notes"]).json;
      expect([backups.length, backups[0].error]).toEqual([4, expect.stringContaining(why)]);
      expect(backups[0].error.length).toBeLessThan(400);
    }
    // An index without backups, as in a directory.
    expect(list(["missing"]).json).toEqual({ backups: [] });
    await set({ objects: { [`${place}/indexes/a.txt`]: "", [`${place}/indexes/notes/`]: "" } });
    expect(list().err).toContain("no backups are at s3://");
    await set({ objects: settings.objects });
  });

  test("says what is wrong, and never a key", async () => {
    const refused = (why: string, env = {}, at?: string): void => {
      const r = list([], env, at);
      expect([r.code, r.err]).toEqual([1, expect.stringContaining(why)]);
    };
    refused("403 SignatureDoesNotMatch", { AWS_SECRET_ACCESS_KEY: "Hush/other" });
    refused("403 InvalidAccessKeyId", { AWS_ACCESS_KEY_ID: "TESTID1" });
    refused("another `region`", {}, "s3://my.bucket");
    refused("404 NoSuchBucket", {}, "s3://other?region=here-1");
    refused("no backups are at", {}, "s3://my.bucket/other?region=here-1");
    refused("AWS_SECRET_ACCESS_KEY is not set", { AWS_SECRET_ACCESS_KEY: "" });
    refused("AWS_SESSION_TOKEN has a line break", { AWS_SESSION_TOKEN: "Token+\n" });
    refused("AWS_ENDPOINT_URL must give https://", { AWS_ENDPOINT_URL: "127.0.0.1:1" });
    const tls = { AWS_ENDPOINT_URL: "https://127.0.0.1:1" };
    refused("cannot use AWS_CA_BUNDLE: a.jsonl: no PEM", { ...tls, AWS_CA_BUNDLE: "a.jsonl" });
    refused("cannot use AWS_CA_BUNDLE: gone.pem: ", { ...tls, AWS_CA_BUNDLE: "gone.pem" });
    refused("127.0.0.1:1: ", tls);

    await set({ ahead: 3600 });
    refused("403 RequestTimeTooSkewed; the clock here says 20");
    await set({ ahead: 0, change: { from: "</IsTruncated>", to: "" } });
    refused("is not the XML of an S3 service");
    // The token for the second page leads to the first.
    await set({ change: { from: "&amp;2<", to: "&amp;0<" } });
    refused("does not advance");
    // Only a known code is repeated.
    for (const code of [settings.id, `Invalid${settings.id}`, settings.token!, "&#27;[2J"]) {
      await set({ change: { from: "NoSuchBucket", to: code } });
      refused(`${endpoint.slice(7)} answered 404\n`, {}, "s3://other?region=here-1");
    }
    await set({ change: null });

    expect(run(dir, ["list-backups", "gs://b"]).err).toContain("`gs://` is not supported");
  });

  const from = `s3://my.bucket/${place}?region=here-1`;
  const partial = (...name: string[]): string => path.join(dir, "data/.notes.restore", ...name);
  const restore = (...words: string[]) => {
    const r = run(dir, ["restore", "notes", from, "--force", ...words], awsEnv());
    expect([/TESTID/, /Hush/, /Token\+/, /Signature/].some((s) => s.test(r.err))).toBe(false);
    return r;
  };
  /** Hashes by name, of an index and of its newest backup. */
  const filesOf = (index: string): Record<string, string> =>
    Object.fromEntries(
      fs
        .readdirSync(index, { recursive: true, encoding: "utf8" })
        .filter((name) => fs.statSync(path.join(index, name)).isFile())
        .filter((name) => !["state.shm", "writer.lock"].includes(name))
        .map((name) => {
          const data = fs.readFileSync(path.join(index, name));
          return [
            name.replaceAll("\\", "/"),
            new Bun.CryptoHasher("sha256").update(data).digest("hex"),
          ];
        }),
    );
  const newest = (): Record<string, string> => {
    const lists = path.join(dir, "saved/indexes/notes");
    const last = fs.readdirSync(lists).toSorted().at(-1)!;
    const { files } = JSON.parse(fs.readFileSync(path.join(lists, last), "utf8")).backup;
    return Object.fromEntries(
      Object.entries(files as Record<string, { sha256: string }>).map(([n, f]) => [n, f.sha256]),
    );
  };
  /** In the store, where packed files have a longer name. */
  const nameOf = (hash: string): string => {
    const name = `files/${hash.slice(0, 2)}/${hash}`;
    return fs.existsSync(path.join(dir, "saved", `${name}.zst`)) ? `${name}.zst` : name;
  };
  const stored = (hash: string): string => path.join(dir, "saved", nameOf(hash));
  const keyOf = (hash: string): string => `${place}/${nameOf(hash)}`;
  const expectRestored = (r: ReturnType<typeof run>): void => {
    expect([r.code, r.json?.documents]).toEqual([0, 30_001]);
    expect(filesOf(path.join(dir, "data/notes"))).toEqual(newest());
    expect(fs.existsSync(partial())).toBe(false);
  };

  test("restores what the bucket has, the newest or an older one", async () => {
    await set({});
    expectRestored(restore());
    const asked = await set({});
    expect(asked.some((url) => url.includes("continuation-token"))).toBe(true);
    if (process.platform !== "win32") {
      expect(fs.statSync(path.join(dir, "data/notes")).mode & 0o777).toBe(0o700);
    }
    const second = list(["notes"]).json.backups[2].at;
    expect(restore("--at", second).json).toEqual({ index: "notes", at: second, documents: 1 });
    expect(restore("--at", "2020-01-01").err).toContain("not a usable backup");
    expect(run(dir, ["restore", "notes", from], awsEnv()).err).toContain("use --force");
    expect(run(dir, ["search", "notes", "word"]).json.total_hits).toBe(1);
    expectRestored(restore());
  });

  test("gets past a fault in any request", async () => {
    // Four files are fetched at once, so each of these is for another one.
    const each = [{ cut: true }, { status: 503 }, { status: 500 }, { flip: true }].map((fault) => ({
      ...fault,
      meet: 4,
    }));
    await set({ faults: { on: "/files/", each } });
    expectRestored(restore());
    expect((await set({})).some((url) => / bytes=\d+-$/.test(url))).toBe(true);
    for (const ranges of ["whole", "wrong"] as const) {
      await set({ faults: { on: "/files/", each: [{ cut: true }, { cut: true }] }, ranges });
      expectRestored(restore());
    }
    await set({ ranges: null, faults: { on: "", each: [{ status: 503 }] } });
    expect(list(["notes"]).json.backups.length).toBe(4);
    // The list of the backup.
    await set({ faults: { on: ".json", each: [{ cut: true }] } });
    expectRestored(restore());
    await set({ faults: null });
  }, 30_000);

  test("goes on after it was killed at any request", async () => {
    await set({ faults: null });
    expectRestored(restore());
    const isFile = (url: string): boolean => url.includes("/files/");
    const all = await set({});
    const first = all.findIndex(isFile);
    const files = newest();
    const total = all.filter(isFile).length;
    expect(total).toBeGreaterThan(8);
    for (let k = 0; k < all.length; k++) {
      const before = filesOf(path.join(dir, "data/notes"));
      await set({ faults: { on: "", each: [...Array(k).fill(null), { hold: true }] } });
      const child = spawn(BIN, ["restore", "notes", from, "--force"], {
        cwd: dir,
        env: { ...process.env, ...awsEnv() },
        stdio: "ignore",
      });
      const exited = new Promise((done) => child.once("exit", done));
      const held = await (await fetch(`${endpoint}/held`)).text();
      expect(isFile(held)).toBe(k >= first);
      const hash = held.split("/").at(-1)!.replace(".zst", "");
      const half = isFile(held) ? Math.floor(fs.statSync(stored(hash)).size / 2) : 0;
      if (half > 0) {
        const names = Object.keys(files).filter((name) => files[name] === hash);
        await until("half of the file", async () =>
          names.some((name) => fs.statSync(partial(name)).size === half),
        );
      }
      child.kill("SIGKILL");
      await exited;
      expect(filesOf(path.join(dir, "data/notes"))).toEqual(before);
      await set({ faults: null });
      expectRestored(restore());
      const again = (await set({})).filter(isFile);
      if (half > 0) {
        expect(again.some((url) => url.endsWith(`${keyOf(hash)} bytes=${half}-`))).toBe(true);
      }
      // All that were asked for before this one are there, except for three on other connections.
      expect(again.length).toBeLessThanOrEqual(total - Math.max(0, k - first - 3));
    }
  }, 60_000);

  test("keeps only what fits of a stopped restore", async () => {
    const files = newest();
    const half = (hash: string): Buffer => {
      const data = fs.readFileSync(stored(hash));
      return data.subarray(0, data.length / 2);
    };
    const [done, cut, wrong, long] = Object.keys(files).filter(
      (name) => name.includes("/") && fs.statSync(stored(files[name]!)).size > 100,
    ) as [string, string, string, string];
    expect(long).toBeDefined();
    const leave = (mode = 0o700): void => {
      for (const name of [done, cut, wrong, long]) {
        fs.mkdirSync(path.dirname(partial(name)), { recursive: true });
      }
      fs.chmodSync(partial(), mode);
      fs.mkdirSync(partial("seg_987654"));
      fs.writeFileSync(partial("seg_987654/meta.json"), "{}");
      fs.writeFileSync(partial("state.shm"), "old");
      fs.copyFileSync(stored(files[done]!), partial(done));
      fs.writeFileSync(partial(cut), half(files[cut]!));
      fs.writeFileSync(partial(wrong), half(files[wrong]!).fill(7));
      fs.writeFileSync(
        partial(long),
        Buffer.concat([fs.readFileSync(stored(files[long]!)), half(files[long]!)]),
      );
    };
    const ranges = async (): Promise<string[][]> => {
      const all = await set({});
      return [done, cut, wrong, long].map((name) =>
        all
          .filter((url) => url.includes(keyOf(files[name]!)))
          .map((url) => (url.includes(" bytes=") ? "rest" : "whole")),
      );
    };
    expect([done, cut, wrong, long].some((n) => stored(files[n]!).endsWith(".zst"))).toBe(true);
    leave();
    await set({});
    expectRestored(restore());
    expect(await ranges()).toEqual([[], ["rest"], ["rest", "whole"], ["whole"]]);
    // It was unpacked before the restore stopped.
    leave();
    fs.copyFileSync(path.join(dir, "data/notes", done), partial(done));
    expectRestored(restore());
    expect((await ranges())[0]).toEqual([]);

    if (process.platform !== "win32") {
      // Others could have written to it.
      leave(0o755);
      expectRestored(restore());
      expect(await ranges()).toEqual([["whole"], ["whole"], ["whole"], ["whole"]]);
      // A link is not written through.
      const outside = path.join(dir, "outside");
      fs.writeFileSync(outside, "mine");
      leave();
      fs.rmSync(partial(cut));
      fs.symlinkSync(outside, partial(cut));
      expectRestored(restore());
      expect(fs.readFileSync(outside, "utf8")).toBe("mine");
    }
    leave();
    fs.writeFileSync(partial("photo.jpg"), "");
    expect(restore().err).toContain("photo.jpg is not part of");
    expect(fs.existsSync(partial(done))).toBe(true);
    fs.rmSync(partial(), { recursive: true });
    // One from a directory starts afresh and leaves nothing.
    leave();
    expect(run(dir, ["restore", "notes", "saved", "--force"]).code).toBe(0);
    expect(fs.existsSync(partial())).toBe(false);
  });

  test("takes files that another zstd has packed since, also after a broken connection", async () => {
    const objects = { ...settings.objects };
    const packed = Object.keys(objects).filter((key) => key.endsWith(".zst"));
    expect(packed.length).toBeGreaterThan(4);
    for (const key of packed) {
      const raw = Bun.zstdDecompressSync(Buffer.from(objects[key]!, "base64"));
      objects[key] = Buffer.from(Bun.zstdCompressSync(raw, { level: 1 })).toString("base64");
    }
    await set({
      objects,
      faults: { on: ".zst", each: Array.from({ length: 4 }, () => ({ cut: true, meet: 4 })) },
    });
    expectRestored(restore());
    const asked = (await set({})).filter((url) => url.includes(".zst"));
    const names = Object.values(newest()).filter((hash) => nameOf(hash).endsWith(".zst"));
    // Each once, and the rest of four.
    expect(asked.length).toBe(names.length + 4);
    expect(asked.filter((url) => / bytes=\d+-$/.test(url)).length).toBe(4);
    await set({ objects: settings.objects, faults: null });
  });

  test("stops the other files when one cannot be had", async () => {
    const [no, busy] = [{ status: 403, meet: 4 }, { status: 503 }];
    const each = [{ ...busy, meet: 4 }, no, { meet: 4 }, { meet: 4 }, ...Array(60).fill(busy)];
    await set({ faults: { on: "/files/", each } });
    expect(restore().err).toContain("answered 403");
    // Two may have asked for their next file before the refusal was known.
    expect(
      (await set({ faults: null })).filter((url) => url.includes("/files/")).length,
    ).toBeLessThan(7);
    expectRestored(restore());
  });

  test.skipIf(process.platform === "win32")("writes to no file that has another name", async () => {
    const index = path.join(dir, "data/notes");
    expect(restore("--at", list(["notes"]).json.backups[2].at).code).toBe(0);
    const before = filesOf(index);
    const files = newest();
    expect(before["manifest.json"]).not.toBe(files["manifest.json"]);
    fs.mkdirSync(partial(), { mode: 0o700 });
    for (const name of ["l0.wal", "manifest.json"]) {
      fs.linkSync(path.join(index, name), partial(name));
    }
    const last = Object.keys(files)
      .filter((name) => fs.statSync(stored(files[name]!)).size > 0)
      .toSorted()
      .at(-1)!;
    await set({ objects: { ...settings.objects, [keyOf(files[last]!)]: null } });
    expect(restore().err).toContain("the backup lacks ");
    expect(filesOf(index)).toEqual(before);
    await set({ objects: settings.objects });
    expectRestored(restore());
  });

  test("leaves the index alone when the bucket has a file no more, or a damaged one", async () => {
    const files = newest();
    const index = filesOf(path.join(dir, "data/notes"));
    const { objects } = settings;
    const name = Object.keys(files).find((n) => n.endsWith("/docstore.bin"))!;
    const key = keyOf(files[name]!);
    const { [key]: good, ...others } = objects;
    const data = Buffer.from(good!, "base64");
    const refused = async (without: Settings["objects"], why: string): Promise<void> => {
      await set({ objects: without });
      expect(restore().err).toContain(why);
      expect(filesOf(path.join(dir, "data/notes"))).toEqual(index);
      expect(fs.existsSync(partial())).toBe(true);
    };
    await refused(others, `the backup lacks ${name}: `);
    const list = Object.keys(objects)
      .toSorted()
      .findLast((k) => /notes\/20.*Z\.json$/.test(k))!;
    await refused({ ...objects, [list]: null }, "the backup lacks its list: ");
    for (const bad of [
      data.subarray(0, 9),
      Buffer.concat([data, data]),
      Buffer.from(data).fill(1, 0, 1),
    ]) {
      // Twice, as the second goes on from what the first has left.
      for (let i = 0; i < 2; i++) {
        await refused(
          { ...others, [key]: bad.toString("base64") },
          `${name} is damaged in the backup`,
        );
      }
    }
    await set({ objects, change: null, faults: { on: ".json", each: [{ status: 403 }] } });
    expect(restore().err).toContain("answered 403");
    await set({ faults: null });
    expectRestored(restore());
  });

  describe("backup", () => {
    const to = "s3://my.bucket/new/store?region=here-1";
    const backup = (...words: string[]) => {
      const r = run(dir, ["backup", to, "notes", ...words], awsEnv());
      expect([/TESTID/, /Hush/, /Token\+/, /Signature/].some((s) => s.test(r.err))).toBe(false);
      return r;
    };
    const objects = async (): Promise<Record<string, string>> =>
      (await fetch(`${endpoint}/objects`)).json() as Promise<Record<string, string>>;
    /** Every list names only files that are there, with the content that belongs to their names. */
    const expectWhole = async (backups: number): Promise<void> => {
      const all = await objects();
      const sha256 = (data: Uint8Array): string =>
        new Bun.CryptoHasher("sha256").update(data).digest("hex");
      const lists = Object.keys(all).filter((key) => key.startsWith("new/store/indexes/"));
      expect(lists.length).toBe(backups);
      for (const key of lists) {
        const { files } = JSON.parse(atob(all[key]!)).backup as {
          files: Record<string, { size: number; sha256: string; packed?: number }>;
        };
        for (const f of Object.values(files)) {
          const name = `new/store/files/${f.sha256.slice(0, 2)}/${f.sha256}`;
          const data = Buffer.from(all[f.packed === undefined ? name : `${name}.zst`]!, "base64");
          expect(data.length).toBe(f.packed ?? f.size);
          const raw = f.packed === undefined ? data : await Bun.zstdDecompress(data);
          expect(sha256(raw)).toBe(f.sha256);
        }
      }
    };
    const leftovers = (): string[] =>
      fs.readdirSync(path.join(dir, "data")).filter((n) => /\.backup(\.new)?$/.test(n));
    const add = (id: number): void => {
      fs.writeFileSync(path.join(dir, "c.jsonl"), `{"id":${id},"title":"added ${id}"}`);
      expect(run(dir, ["import", "notes", "c.jsonl"]).code).toBe(0);
    };

    test("stores an index once, and restores it", async () => {
      await set({ objects: {}, faults: null });
      const first = backup();
      expect([first.code, first.err]).toEqual([0, ""]);
      const [made] = first.json.backups;
      // Two files of an index can be the same, and are sent once.
      expect(made.new_bytes).toBeLessThanOrEqual(made.stored_bytes);
      expect(made.new_bytes).toBeGreaterThan(made.stored_bytes * 0.9);
      await expectWhole(1);
      const sent = (await set({})).filter((url) => url.startsWith("PUT "));
      expect(sent[0]).toBe("PUT /my.bucket/new/store/talonsearch-backups");
      expect(sent.at(-1)).toBe(`PUT /my.bucket/new/store/indexes/notes/${made.at}.json`);
      expect(new Set(sent).size).toBe(sent.length);

      // Nothing has changed, so only the list is sent.
      expect(backup().json.backups[0].new_bytes).toBe(0);
      expect((await set({})).filter((url) => url.startsWith("PUT ")).length).toBe(1);
      // Also without what the last one knew of the files.
      fs.rmSync(path.join(dir, "data/.notes.backup.json"));
      expect(backup().json.backups[0].new_bytes).toBe(0);
      const index = filesOf(path.join(dir, "data/notes"));
      add(40_001);
      const { new_bytes, stored_bytes } = backup().json.backups[0];
      expect(new_bytes).toBeGreaterThan(0);
      expect(new_bytes).toBeLessThan(stored_bytes / 2);
      await expectWhole(4);
      expect(leftovers()).toEqual([]);

      const back = run(dir, ["restore", "notes", to, "--force", "--at", made.at], awsEnv());
      expect([back.code, back.json.documents]).toEqual([0, made.documents]);
      expect(filesOf(path.join(dir, "data/notes"))).toEqual(index);
      const listed = run(dir, ["list-backups", to], awsEnv()).json.backups;
      expect(listed.map((b: { error?: string }) => b.error)).toEqual(Array(4).fill(undefined));
    }, 30_000);

    test("sends a file again that is missing or cut", async () => {
      const all = await objects();
      const files = Object.keys(all).filter((key) => key.includes("/files/"));
      const large = files.toSorted((a, b) => all[b]!.length - all[a]!.length);
      const { [large[0]!]: _, ...rest } = all;
      rest[large[1]!] = btoa("cut");
      const lists = Object.keys(all).filter((key) => key.includes("/indexes/")).length;
      await set({ objects: rest });
      const r = backup();
      expect([r.code, r.err]).toEqual([0, ""]);
      expect(r.json.backups[0].new_bytes).toBeGreaterThan(3);
      await expectWhole(lists + 1);
    }, 30_000);

    test("gets past a fault in any request, and stops at a refusal", async () => {
      const faults = [{ status: 503 }, { drop: true }, { status: 500 }];
      for (const on of ["/files/", "talonsearch-backups", ".json", "list-type"]) {
        await set({ objects: {}, faults: { on, each: faults.flatMap((f) => [f, null]) } });
        const r = backup();
        expect([on, r.code, r.err]).toEqual([on, 0, ""]);
        await expectWhole(1);
      }
      await set({ objects: {}, faults: { on: "/files/", each: [null, null, { status: 403 }] } });
      const r = backup();
      expect([r.code, r.err]).toEqual([1, expect.stringMatching(/cannot write .* answered 403/)]);
      await expectWhole(0);
      expect(leftovers()).toEqual([]);
      // What it had sent is used.
      await set({ faults: null });
      expect(backup().code).toBe(0);
      const sent = (await set({})).filter((url) => url.startsWith("PUT "));
      expect(sent.some((url) => url.endsWith("talonsearch-backups"))).toBe(false);
      await expectWhole(1);
    }, 60_000);

    test("leaves no broken backup when it is killed at any request", async () => {
      await set({ objects: {}, faults: null });
      expect(backup().code).toBe(0);
      const total = (await set({})).length;
      expect(total).toBeGreaterThan(10);
      for (let k = 0; k < total; k++) {
        await set({
          objects: {},
          faults: { on: "", each: [...Array(k).fill(null), { hold: true }] },
        });
        const child = spawn(BIN, ["backup", to, "notes"], {
          cwd: dir,
          env: { ...process.env, ...awsEnv() },
          stdio: "ignore",
        });
        const ended = new Promise((done) => child.once("exit", done));
        const url = await (await fetch(`${endpoint}/held`)).text();
        child.kill("SIGKILL");
        await ended;
        // The last request reads the list back.
        const done = k === total - 1 ? 1 : 0;
        expect([
          url,
          Object.keys(await objects()).filter((o) => o.endsWith(".json")).length,
        ]).toEqual([url, done]);
        await expectWhole(done);
        await set({ faults: null });
        expect(backup().code).toBe(0);
        await expectWhole(done + 1);
        expect(leftovers()).toEqual([]);
      }
    }, 120_000);

    test("refuses a path with other files, and to delete", async () => {
      const other = { "new/store/photo.jpg": "" };
      await set({ objects: other });
      expect(backup().err).toContain("s3://my.bucket/new/store/ has other files in it");
      expect(backup("--keep", "3").err).toContain("`--keep` does not work with a bucket yet");
      expect(await objects()).toEqual(other);
      await set({ objects: settings.objects });
    });
  });
});

describe("talonsearch command", () => {
  test("init, import, search and check without a database", () => {
    const dir = project("files");
    expect(run(dir, ["init"]).json.indexes).toEqual(["articles"]);
    expect(run(dir, ["init"]).err).toContain("already exists");
    fs.writeFileSync(
      path.join(dir, "talonsearch.json"),
      JSON.stringify({
        indexes: {
          products: {
            fields: { id: "sku", title: "name", body: ["summary", "notes"] },
            stored: ["price"],
            id_type: "string",
          },
        },
      }),
    );
    fs.writeFileSync(
      path.join(dir, "p.csv"),
      'sku,name,summary,notes,price\nm-1,Enamel Mug,"Camping, outdoors",,12.50\np-1,Tin Plate,Flat,"two\nlines",3\n',
    );
    expect(run(dir, ["import", "products", "p.csv"]).json).toEqual({
      index: "products",
      written: 2,
    });
    const hit = run(dir, ["search", "products", "@summary camping"]).json.hits[0];
    expect(hit.id).toBe("m-1");
    expect(hit.doc.price).toBe("12.50");

    fs.writeFileSync(path.join(dir, "p.jsonl"), '{"sku":"m-1","name":"Enamel Mug XL"}\n');
    expect(run(dir, ["import", "products", "p.jsonl", "--replace"]).json).toEqual({
      index: "products",
      written: 1,
      unchanged: 0,
      deleted: 1,
    });
    fs.writeFileSync(path.join(dir, "bad.jsonl"), '{"sku":"a"}\n{"sku":"b","nam":"x"}\n');
    const bad = run(dir, ["import", "products", "bad.jsonl"]);
    expect(bad.code).toBe(1);
    expect(bad.err).toContain("bad.jsonl line 2: document");
    expect(bad.err).toContain("did you mean `name`");
    expect(run(dir, ["check"]).json.ok).toBe(true);
    expect(run(dir, ["sync"]).err).toContain("no index in the config has a `source`");
    expect(run(dir, ["search", "nope", "x"]).err).toContain("no index `nope`");
  });

  test("refuses to run on settings the index was not built with", () => {
    const dir = project("changed", { indexes: { a: {} } });
    fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"x"}\n');
    expect(run(dir, ["import", "a", "a.jsonl"]).code).toBe(0);
    project("changed", { indexes: { a: { stemmer: "none" } } });
    expect(run(dir, ["import", "a", "a.jsonl"]).err).toContain("built with a different stemmer");
  });

  test("sync without a source names the command for a file, which works", () => {
    const dir = project("no-source", { indexes: { a: {} } });
    fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"x"}\n');
    const r = run(dir, ["sync", "a"]);
    const command = /`talonsearch (import a <file> --replace)`/.exec(r.err)?.[1];
    expect([r.code, command]).toEqual([1, "import a <file> --replace"]);
    const words = command!.replace("<file>", "a.jsonl").split(" ");
    expect(run(dir, words).json).toMatchObject({ index: "a", written: 1 });
  });

  test("a request gives the results and the errors of the server", async () => {
    const http = `127.0.0.1:${await freePort()}`;
    const dir = project("request", {
      data_dir: "./data",
      http,
      indexes: {
        plain: {},
        mapped: {
          fields: { id: "sku", title: "name", tenant_id: "account" },
          stored: ["price"],
          id_type: "string",
        },
      },
    });
    const save = (name: string, rows: unknown[]) =>
      fs.writeFileSync(path.join(dir, name), rows.map((r) => JSON.stringify(r)).join("\n"));
    const ids = Array.from({ length: 30 }, (_, i) => i + 1);
    const status = (i: number) => (i % 3 === 0 ? "old" : "active");
    save(
      "plain.jsonl",
      ids.map((id) => ({ id, tenant_id: 1, status: status(id), title: `mug ${id}`, body: "tin" })),
    );
    save(
      "mapped.jsonl",
      ids.map((i) => ({ sku: `m-${i}`, account: i % 2, name: `mug ${i}`, price: i / 4 })),
    );
    for (const index of ["plain", "mapped"]) {
      expect(run(dir, ["import", index, `${index}.jsonl`]).code).toBe(0);
    }
    const bodies: Record<string, string[]> = {
      plain: [
        '{"q":"mug"}',
        '{"q":"mug","filter":{"status":"active"},"facets":true,"exact_total":true,"limit":3}',
        '{"q":"tin","snippets":true,"include_docs":true,"offset":2,"sort_by":"id_desc"}',
        '{"query":{"kind":"infix","needle":"mu"},"explain":true}',
        '{"q":"mug","limt":3}',
        '{"q":"mug","filter":{"tenant_id":null}}',
        '{"q":"mug","unset_filters":["tenant_id"]}',
        '{"limit":3}',
        '{"q":',
        "",
      ],
      mapped: [
        '{"q":"@name mug","filter":{"account":1},"include_docs":true}',
        '{"q":"mug","filter":{"acount":1}}',
        '{"q":"mug","filter":{"account":null}}',
      ],
    };
    const server = spawn(BIN, ["serve"], { cwd: dir, stdio: "ignore" });
    try {
      await until("the server", async () => (await fetch(`http://${http}/health`)).ok);
      const seen = new Set<number>();
      for (const [index, list] of Object.entries(bodies)) {
        for (const body of list) {
          const url = `http://${http}/indexes/${index}/search`;
          const answer = await fetch(url, { method: "POST", body });
          const wanted = (await answer.json()) as { error?: string };
          seen.add(answer.status);
          fs.writeFileSync(path.join(dir, "body.json"), body);
          for (const [file, input] of [
            ["body.json", ""],
            ["-", body],
          ] as const) {
            const r = run(dir, ["search", index, "--request", file], {}, input);
            const got = r.code === 0 ? r.json : r.err;
            expect([body, got]).toEqual([
              body,
              answer.ok ? wanted : `talonsearch: ${wanted.error}\n`,
            ]);
          }
        }
      }
      expect([...seen].toSorted()).toEqual([200, 400]);

      // The server has the index open, so nothing else can write to it.
      const place = `./${path.join("data", "plain")}`.replaceAll("/", path.sep);
      for (const words of [
        ["import", "plain", "plain.jsonl"],
        ["import", "plain", "plain.jsonl", "--replace"],
      ]) {
        const r = run(dir, words);
        expect(r.code).toBe(1);
        expect(r.err).toContain(`${place} is already open for writing`);
        expect(r.err).toContain("send the documents to that server over HTTP, or stop it first");
        expect(r.err).not.toContain("open_read_only_live");
      }
      expect(run(dir, ["backup", "saved", "plain"]).code).toBe(0);
      const restored = run(dir, ["restore", "plain", "saved", "--force"]);
      expect([restored.code, restored.err]).toEqual([
        1,
        expect.stringContaining(`${place} is already open for writing`),
      ]);
    } finally {
      const gone = new Promise((done) => server.once("exit", done));
      server.kill("SIGKILL");
      await gone;
    }
  });

  test("a search is a query or a request, not both", () => {
    const dir = project("one-search", { indexes: { a: {} } });
    fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"x"}\n');
    expect(run(dir, ["import", "a", "a.jsonl"]).code).toBe(0);
    fs.writeFileSync(path.join(dir, "q.json"), '{"q":"x"}');
    for (const [words, why] of [
      [["search", "a", "x", "--request", "q.json"], "as <query> or in --request, not both"],
      [["search", "a", "--request", "q.json", "--limit", "3"], "put `limit` in the request"],
      [["search", "a", "--request", '{"q":"x"}'], "--request takes a file, or '-' for stdin"],
      [["search", "a", "--request"], "--request needs a value"],
      [["search", "a"], "usage: talonsearch search <index> <query>, or"],
      [["import", "a", "a.jsonl", "--request", "q.json"], "only works with `talonsearch search`"],
    ] as const) {
      const r = run(dir, [...words]);
      expect([r.code, r.out, r.err]).toEqual([1, "", expect.stringContaining(why)]);
    }
    expect(run(dir, ["search", "a", "--request", "q.json"]).json.total_hits).toBe(1);
  });

  test("--help after a command prints its part of the whole help, and an example that runs", () => {
    const dir = project("help", { indexes: { products: {} } });
    const help = (...words: string[]): string => run(dir, [...words, "--help"]).out;
    const whole = help();
    expect(run(dir, []).out).toBe(whole);
    expect(help("nonsense")).toBe(whole);
    const flags = (text: string) => [...text.matchAll(/^ {2}(--[a-z-]+)/gm)].map((m) => m[1]);
    const own: Record<string, string[]> = {
      init: ["--url", "--force"],
      check: [],
      import: ["--replace", "--allow-empty"],
      sync: ["--rebuild", "--allow-empty"],
      serve: [],
      search: ["--limit", "--request"],
      backup: ["--keep"],
      "list-backups": [],
      restore: ["--force", "--at"],
    };
    const commands = whole.slice(whole.indexOf("COMMANDS:"), whole.indexOf("OPTIONS:"));
    expect([...commands.matchAll(/^ {2}([a-z-]+)/gm)].map((m) => m[1])).toEqual(Object.keys(own));

    fs.writeFileSync(
      path.join(dir, "products.jsonl"),
      '{"id":1,"title":"mug","status":"active"}\n{"id":2,"title":"mug","status":"sold"}\n',
    );
    const results: Record<string, unknown> = {};
    for (const [command, options] of Object.entries(own)) {
      const part = help(command);
      expect(help(command, "products")).toBe(part);
      expect(part).toMatch(new RegExp(`^ {2}${command}\\b`, "m"));
      expect([command, flags(part)]).toEqual([command, ["--config", ...options]]);
      const [text, example] = part.split("\nEXAMPLE:\n  ") as [string, string];
      const about = (line: string) => line.slice(29);
      const known = new Set(whole.split("\n").flatMap((line) => [line, about(line)]));
      for (const line of text.split("\n")) {
        expect(known.has(line) || known.has(about(line))).toBe(true);
      }
      // `serve` does not end, `sync` needs a database, and Windows has another shell.
      if (command === "serve" || command === "sync" || process.platform === "win32") {
        continue;
      }
      const at = command === "init" ? project("help-init") : dir;
      const PATH = `${path.dirname(BIN)}${path.delimiter}${process.env["PATH"]}`;
      const env = { ...process.env, DATABASE_URL: "", PATH };
      const r = spawnSync("sh", ["-c", example], { cwd: at, encoding: "utf8", env });
      expect(r.status, `${example}\n${r.stderr}`).toBe(0);
      results[command] = JSON.parse(r.stdout);
    }
    expect(help("import")).toContain("stored values come back as text");
    expect(help("search")).not.toContain("--replace");
    expect(help("restore")).toContain("restore: replace an existing index");
    expect(help("restore")).not.toContain("init: replace");
    if (process.platform !== "win32") {
      expect(results["search"]).toMatchObject({ hits: [{ id: 1 }], total_hits: 1 });
    }
  });
});

test("names an address that is in use, and what to do", async () => {
  const other = net.createServer().listen(0, "127.0.0.1");
  await new Promise((done) => other.once("listening", done));
  const http = `127.0.0.1:${(other.address() as net.AddressInfo).port}`;
  const dir = project("in-use", { http, indexes: { a: {} } });
  fs.renameSync(path.join(dir, "talonsearch.json"), path.join(dir, "staging.json"));
  const daemon = path.join(path.dirname(BIN), `talonsearchd${exe}`);
  const args = ["--data-dir", path.join(dir, "daemon"), "--http", http];
  const alone = spawnSync(daemon, args, { encoding: "utf8", timeout: 10_000 });
  const served = run(dir, ["serve", "--config", "staging.json"]);
  other.close();
  expect([alone.status, served.code]).toEqual([1, 1]);
  for (const err of [alone.stderr, served.err]) {
    expect(err).toContain(`${http} is already in use: stop the program that listens there`);
    expect(err).toContain(
      "`--http` of talonsearchd, `http` in the configuration file of talonsearch",
    );
  }
});

test.skipIf(process.platform === "win32")(
  "never takes a Unix socket from a running server, and replaces one left behind",
  async () => {
    const dir = project("socket", { http: "none", http_unix: "s.sock", indexes: { a: {} } });
    const sock = path.join(dir, "s.sock");
    const start = async () => {
      const p = spawn(BIN, ["serve"], { cwd: dir, stdio: ["ignore", "pipe", "ignore"] });
      await new Promise((done) => p.stdout.once("data", done));
      return p;
    };
    const kill = async (p: ChildProcess) => {
      const gone = new Promise((done) => p.once("exit", done));
      p.kill("SIGKILL");
      await gone;
    };
    const names = async () => (await fetch("http://x/indexes", { unix: sock })).text();
    const daemon = (at: string) =>
      spawnSync(
        path.join(path.dirname(BIN), "talonsearchd"),
        ["--data-dir", path.join(dir, "other"), "--http", "none", "--http-unix", at],
        { encoding: "utf8", timeout: 10_000 },
      );

    const first = await start();
    try {
      const second = daemon(sock);
      expect(second.status).toBe(1);
      expect(second.stdout).not.toContain("READY");
      expect(second.stderr).toContain(`${sock} is already in use: stop the program that listens`);
      expect(await names()).toContain('"a"');
      // Also when the first one is stopped for a while and answers nobody.
      first.kill("SIGSTOP");
      expect(daemon(sock).stderr).toContain(`${sock} is already in use`);
      first.kill("SIGCONT");
      expect(await names()).toContain('"a"');
    } finally {
      await kill(first);
    }
    expect(fs.existsSync(sock)).toBe(true);
    const next = await start();
    try {
      expect(await names()).toContain('"a"');
    } finally {
      await kill(next);
    }

    // Another kind of program, which knows nothing of the lock.
    const other = net.createServer().listen(path.join(dir, "o.sock"));
    await new Promise((done) => other.once("listening", done));
    const beside = daemon(path.join(dir, "o.sock"));
    other.close();
    expect(beside.stderr).toContain("o.sock is already in use");

    const file = path.join(dir, "notes.txt");
    fs.writeFileSync(file, "kept");
    expect(daemon(file).stderr).toContain("is a file, not a socket");
    expect(fs.readFileSync(file, "utf8")).toBe("kept");
  },
);

test("a server on port 0 says which port it got", async () => {
  const dir = project("port-zero", { http: "127.0.0.1:0", indexes: { a: {} } });
  const p = spawn(BIN, ["serve"], { cwd: dir, stdio: ["ignore", "ignore", "pipe"] });
  try {
    const said = await new Promise<string>((done) => {
      let log = "";
      p.stderr.on("data", (c: Buffer) => /indexes=\d/.test((log += String(c))) && done(log));
      p.once("exit", () => done(log));
    });
    const url = /http:\/\/127\.0\.0\.1:\d+/.exec(said)?.[0];
    expect((await fetch(`${url}/health`)).status).toBe(200);
  } finally {
    p.kill();
  }
});

test("a read-only server refuses flush, compact and persist with 403", async () => {
  const dir = project("read-only", { indexes: { a: {} } });
  fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"x"}\n');
  expect(run(dir, ["import", "a", "a.jsonl"]).code).toBe(0);
  const http = `127.0.0.1:${await freePort()}`;
  const args = ["--data-dir", path.join(dir, "talonsearch-data"), "--http", http];
  const p = spawn(
    path.join(path.dirname(BIN), `talonsearchd${exe}`),
    [...args, "--read-only-live"],
    { env: { ...process.env, TALONSEARCH_HTTP_UNIX: "" }, stdio: ["ignore", "pipe", "ignore"] },
  );
  try {
    await new Promise((done) => p.stdout.once("data", done));
    for (const op of ["flush", "compact", "persist"]) {
      const r = await fetch(`http://${http}/indexes/a/${op}`, { method: "POST" });
      expect([op, r.status, await r.json()]).toMatchObject([op, 403, { code: "read_only" }]);
    }
  } finally {
    p.kill("SIGKILL");
  }
});

describe("rebuild", () => {
  test("puts the old index back after an interrupted rebuild, and never adopts other files", () => {
    const dir = project("recover", { indexes: { a: {}, b: {} } });
    fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"kept"}\n');
    expect(run(dir, ["import", "a", "a.jsonl"]).code).toBe(0);
    const data = path.join(dir, "talonsearch-data");
    fs.renameSync(path.join(data, "a"), path.join(data, ".a.previous"));
    fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":2,"title":"added"}\n');
    const r = run(dir, ["import", "a", "a.jsonl"]);
    expect(r.err).toContain("restored `a`");
    expect(run(dir, ["search", "a", "kept"]).json.total_hits).toBe(1);

    fs.mkdirSync(path.join(data, "b"));
    fs.writeFileSync(path.join(data, "b", "letters.txt"), "mine");
    expect(run(dir, ["import", "b", "a.jsonl"]).err).toContain("not part of a TalonSearch index");
    expect(fs.readFileSync(path.join(data, "b", "letters.txt"), "utf8")).toBe("mine");
    expect(run(dir, ["import", "a", "a.jsonl", "--rebuild"]).err).toContain("only works with");
  });
});

/** Runs one of PostgreSQL's programs and returns what it printed. */
function pgRun(name: string, args: string[]): string {
  const r = spawnSync(path.join(PG_BIN ?? "", name), args, { encoding: "utf8" });
  if (r.status !== 0) {
    throw new Error(`${name}: ${r.stderr}`);
  }
  return r.stdout.trim();
}

/** Makes a throwaway PostgreSQL server in `dir`, not started yet. */
function pgInit(dir: string, port: number, settings = ""): void {
  pgRun("initdb", ["-D", dir, "-U", "app", "--auth=trust", "--encoding=UTF8", "--no-sync"]);
  fs.appendFileSync(
    path.join(dir, "postgresql.conf"),
    `listen_addresses='127.0.0.1'\nport=${port}\nunix_socket_directories=''\nwal_level=logical\nfsync=off\n${settings}`,
  );
}

function pgCtl(dir: string, ...args: string[]): void {
  spawnSync(path.join(PG_BIN ?? "", "pg_ctl"), ["-D", dir, "-l", `${dir}.log`, "-w", ...args], {
    stdio: "ignore",
  });
}

interface Sql {
  url: string;
  exec(sql: string): void;
}

/** Runs the same source scenario against either database. */
function databaseSuite(label: string, start: (dir: string) => Promise<Sql>, stop: () => void) {
  describe(label, () => {
    let db: Sql;
    let serve: ChildProcess | null = null;
    // Everything goes through this, so that a database can be away without another address.
    let link: ChildProcess | null = null;
    let front = 0;
    const connect = async (): Promise<void> => {
      const target = /:(\d+)\//.exec(db.url)?.[1];
      const relay = `require("node:net").createServer((c) => {
        const up = require("node:net").connect(${target}, "127.0.0.1");
        for (const [x, y] of [[c, up], [up, c]]) x.on("error", () => {}).on("close", () => y.destroy()).pipe(y);
      }).listen(${front}, "127.0.0.1", () => console.log("up"))`;
      const p = spawn(process.execPath, ["-e", relay], { stdio: ["ignore", "pipe", "inherit"] });
      link = p;
      await new Promise((done) => p.stdout.once("data", done));
    };
    const disconnect = async (): Promise<void> => {
      const gone = new Promise((done) => link?.once("exit", done));
      link?.kill("SIGKILL");
      await gone;
    };
    const pg = label === "PostgreSQL";
    const uuid = (n: number) => `0198c7a2-7e5b-7c31-9f64-0000000000${String(n).padStart(2, "0")}`;

    beforeAll(async () => {
      db = await start(path.join(tmpDir, `db-${label}`));
      front = await freePort();
      await connect();
      const json = pg ? "jsonb" : "longtext";
      db.exec(`CREATE TABLE products (
        id ${pg ? "uuid" : "varchar(36)"} PRIMARY KEY, name text NOT NULL, summary text, description text,
        account_id int, state varchar(20), price ${pg ? "numeric" : "decimal(10,2)"}, attrs ${json},
        in_stock ${pg ? "boolean" : "tinyint(1)"}, created_at timestamp NULL, deleted_at timestamp NULL,
        password_hash text)`);
      db.exec(`CREATE TABLE makers (id int PRIMARY KEY, title varchar(100))`);
      db.exec(`CREATE TABLE notes (id int PRIMARY KEY, title varchar(100), maker_id int)`);
      db.exec(
        `CREATE TABLE notes_big (id char(4) PRIMARY KEY, title varchar(100), intro text, body ${pg ? "text" : "mediumtext"}, deleted_at timestamp NULL)`,
      );
      db.exec(`INSERT INTO products VALUES
        ('${uuid(1)}', 'Enamel Mug', 'Camping', 'Holds 350 ml', 7, 'active', 12.5, '{"colour":"red"}', ${pg ? "true" : "1"}, '2026-03-01 09:00:00', NULL, 'secret'),
        ('${uuid(2)}', 'Old Mug', NULL, NULL, 7, 'active', 1, NULL, NULL, NULL, '2026-01-01 00:00:00', 'secret'),
        ('${uuid(3)}', 'Tin Plate', NULL, 'Flat', 8, 'draft', NULL, NULL, ${pg ? "false" : "0"}, NULL, NULL, 'secret')`);
      db.exec(`INSERT INTO makers VALUES (1, 'Acme Pottery')`);
      db.exec(`INSERT INTO notes VALUES (1, 'Glaze recipe', 1)`);
    }, 60_000);
    afterAll(() => {
      serve?.kill("SIGKILL");
      link?.kill("SIGKILL");
      stop();
    });

    test("drafts, checks, syncs and follows", async () => {
      const dir = project(`src-${label}`);
      const env = { DATABASE_URL: db.url.replace(/:\d+\//, `:${front}/`) };
      const drafted = run(dir, ["init"], env);
      expect(drafted.json.indexes.toSorted()).toEqual(["makers", "notes", "notes_big", "products"]);
      expect(drafted.err).toContain("password_hash");
      const file = path.join(dir, "talonsearch.json");
      const config = JSON.parse(fs.readFileSync(file, "utf8"));
      expect(config.indexes.products.id_type).toBe("string");
      expect(config.indexes.products.fields.body).toEqual(["description", "summary"]);
      expect(config.indexes.products.source).toEqual({
        url: "$DATABASE_URL",
        table: "products",
        soft_delete: "deleted_at",
      });
      expect(fs.readFileSync(file, "utf8")).not.toContain(env.DATABASE_URL);

      const port = await freePort();
      config.http = `127.0.0.1:${port}`;
      config.indexes.products.stored = ["price", "attrs", "in_stock", "summary", "description"];
      delete config.indexes.notes;
      config.indexes.notes_big.fields.body = ["intro", "body"];
      config.indexes.notes_by_maker = {
        fields: { body: "maker" },
        source: {
          url: "$DATABASE_URL",
          query:
            "SELECT n.id, n.title, m.title AS maker FROM notes n JOIN makers m ON m.id = n.maker_id",
          every: "1s",
        },
      };
      fs.writeFileSync(file, JSON.stringify(config));

      expect(run(dir, ["check"], {}).err).toContain("source(s) cannot be read");
      const check = run(dir, ["check", "products"], env).json.indexes[0];
      expect(check.mode).toBe("live");
      expect(check.returned).toHaveLength(2);
      expect(check.returned[0]).toMatchObject({
        name: "Enamel Mug",
        price: 12.5,
        account_id: 7,
        in_stock: pg ? true : 1,
      });
      expect(JSON.stringify(check)).not.toContain("secret");

      expect(run(dir, ["sync"], env).json.indexes).toEqual([
        { index: "makers", written: 1, unchanged: 0, deleted: 0 },
        { index: "notes_big", written: 0, unchanged: 0, deleted: 0 },
        { index: "notes_by_maker", written: 1, unchanged: 0, deleted: 0 },
        { index: "products", written: 2, unchanged: 0, deleted: 0 },
      ]);
      db.exec(`UPDATE products SET name = 'Steel Mug' WHERE id = '${uuid(1)}'`);
      expect(run(dir, ["sync", "products"], env).json.indexes[0]).toEqual({
        index: "products",
        written: 1,
        unchanged: 1,
        deleted: 0,
      });

      // A changed setting needs a rebuild, which swaps in a complete new index.
      config.indexes.makers.stemmer = "none";
      fs.writeFileSync(file, JSON.stringify(config));
      expect(run(dir, ["sync", "makers"], env).err).toContain("--rebuild");
      expect(run(dir, ["sync", "makers", "--rebuild"], env).json.indexes[0].written).toBe(1);
      expect(run(dir, ["search", "makers", "pottery"]).json.total_hits).toBe(1);

      // A rebuild deletes the old directory, so it refuses when someone put a file there.
      const letters = path.join(dir, "talonsearch-data", "makers", "letters.txt");
      fs.writeFileSync(letters, "mine");
      expect(run(dir, ["sync", "makers", "--rebuild"], env).err).toContain("letters.txt");
      expect(fs.readFileSync(letters, "utf8")).toBe("mine");
      fs.rmSync(letters);

      // `check` cannot write to the database, whatever the query says.
      const update = "UPDATE makers SET title = 'hacked'";
      const query = {
        returning: pg ? `${update} RETURNING id, title` : update,
        second: `SELECT id, title FROM makers; COMMIT; BEGIN READ WRITE; ${update}; COMMIT`,
      };
      const sneaky = project(`sneaky-${label}`, {
        indexes: Object.fromEntries(
          Object.entries(query).map(([k, q]) => [
            k,
            { source: { url: "$DATABASE_URL", query: q } },
          ]),
        ),
      });
      const refused = run(sneaky, ["check"], env).json.indexes;
      expect(refused[0].error).toMatch(/read.only/i);
      expect(refused[1].error).toMatch(/multiple commands|SQL syntax/);
      expect(run(dir, ["sync", "makers"], env).json.indexes[0].unchanged).toBe(1);

      // An empty source never empties an index, even through a rebuild.
      db.exec("DELETE FROM makers");
      for (const extra of [[], ["--rebuild"]]) {
        expect(run(dir, ["sync", "makers", ...extra], env).err).toMatch(/allow.empty/);
      }
      expect(run(dir, ["search", "makers", "pottery"]).json.total_hits).toBe(1);
      db.exec("INSERT INTO makers VALUES (1, 'Acme Pottery')");

      const client = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${port}` });
      const products = client.index<Record<string, unknown>, string>("products");
      let log = "";
      const startServe = async () => {
        serve = spawn(BIN, ["serve"], { cwd: dir, env: { ...process.env, ...env } });
        serve.stderr?.on("data", (c) => (log += String(c)));
        log = "";
        await until(`serve to follow (${log})`, async () => log.includes("following changes"));
      };
      // What `sync` read can be served while the database is away.
      const serveWithoutDatabase = async (query: string): Promise<void> => {
        await disconnect();
        const alone = spawn(BIN, ["serve"], { cwd: dir, env: { ...process.env, ...env } });
        let said = "";
        try {
          alone.stderr.on("data", (c) => (said += String(c)));
          await until("serve to wait", async () => said.includes("answering from the last copy"));
          await until("a row", async () => (await products.search(query)).total_hits === 1);
        } finally {
          const gone = new Promise((done) => alone.once("exit", done));
          alone.kill();
          await gone;
          await connect();
        }
      };
      await serveWithoutDatabase("mug");
      // But not the rows of another table than the one the config names now.
      const moved = (table: string, every?: string): string =>
        project(`src-moved-${label}`, {
          http: "none",
          http_unix: "s.sock",
          indexes: { m: { source: { url: "$DATABASE_URL", table, every } } },
        });
      const refuses = async (cwd: string, url = env): Promise<void> => {
        await disconnect();
        const r = run(cwd, ["serve"], url);
        await connect();
        expect([r.code, r.err]).toEqual([1, expect.not.stringContaining("last copy")]);
      };
      expect(run(moved("makers"), ["sync"], env).json.indexes[0].written).toBe(1);
      await refuses(moved("notes"));
      // Nor the rows that another login could read.
      await refuses(moved("makers"), {
        DATABASE_URL: env.DATABASE_URL.replace("//app", "//intern"),
      });

      // It does not answer from those while it waits for the database either, nor when it reads the
      // source on a timer and keeps running.
      await disconnect();
      const other = await freePort();
      const silent = await Promise.all(
        [front, other].map(async (at) => {
          const s = net.createServer(() => {}).listen(at, "127.0.0.1");
          await new Promise((done) => s.once("listening", done));
          return s;
        }),
      );
      const answer = async (
        table: string,
        user: string,
        every?: string,
        at = front,
      ): Promise<unknown> => {
        const cwd = moved(table, every);
        const url = db.url.replace("//app", `//${user}`).replace(/:\d+\//, `:${at}/`);
        const waiting = spawn(BIN, ["serve"], {
          cwd,
          env: { ...process.env, DATABASE_URL: url },
          stdio: "ignore",
        });
        const ask = (route: string): Promise<Response> =>
          fetch(`http://localhost/indexes/m/${route}`, { unix: path.join(cwd, "s.sock") });
        try {
          const found = await until("an answer", () => ask("search?q="));
          const one = await ask("documents/1");
          return [found.status, one.status, ((await found.json()) as { code?: string }).code];
        } finally {
          const gone = new Promise((done) => waiting.once("exit", done));
          waiting.kill();
          await gone;
          fs.rmSync(path.join(cwd, "s.sock"), { force: true });
        }
      };
      for (const every of [undefined, "1h"]) {
        expect(await answer("makers", "app", every)).toEqual([200, 200, undefined]);
        expect(await answer("makers", "intern", every)).toEqual([503, 503, "index_filling"]);
        expect(await answer("notes", "app", every)).toEqual([503, 503, "index_filling"]);
        expect(await answer("makers", "app", every, other)).toEqual([503, 503, "index_filling"]);
      }
      // An import that wrote nothing changes nothing about that.
      expect(run(moved("makers"), ["import", "m", "missing.jsonl"]).code).toBe(1);
      expect(await answer("makers", "app")).toEqual([200, 200, undefined]);
      silent.forEach((s) => s.close());
      await connect();
      // A file is not what the database has.
      fs.writeFileSync(path.join(moved("makers"), "m.jsonl"), '{"id":1,"title":"From a file"}');
      expect(run(moved("makers"), ["import", "m", "m.jsonl"]).code).toBe(0);
      await refuses(moved("makers"));
      if (pg) {
        // Nor part of a table, which is what a first read that fails halfway leaves.
        db.exec(
          "CREATE VIEW broken AS SELECT g AS id, 'row ' || 1 / (60000 - g) AS title FROM generate_series(1, 70000) g",
        );
        const part = project("src-part", {
          http: "none",
          http_unix: "s.sock",
          indexes: { broken: { source: { url: "$DATABASE_URL", table: "broken" } } },
        });
        expect(run(part, ["sync"], env).err).toContain("division by zero");
        expect(run(part, ["search", "broken", "row"]).json.total_hits).toBe(50_000);
        await refuses(part);
        expect(run(part, ["backup", "../part-saved"]).code).toBe(0);
        expect(run(part, ["restore", "broken", "../part-saved", "--force"]).code).toBe(0);
        await refuses(part);
        // The rows that a failed switch has written are not those of the table before it either.
        db.exec("CREATE TABLE vacant (id int PRIMARY KEY, title text)");
        const switched = (table: string): string =>
          project("src-switched", {
            http: "none",
            http_unix: "s.sock",
            indexes: { broken: { source: { url: "$DATABASE_URL", table } } },
          });
        expect(run(switched("vacant"), ["sync"], env).code).toBe(0);
        expect(run(switched("broken"), ["sync"], env).err).toContain("division by zero");
        await refuses(switched("vacant"));
        db.exec("DROP TABLE vacant");
        db.exec("DROP VIEW broken");
      }

      await startServe();
      for (const extra of [[], ["--rebuild"]]) {
        const busy = run(dir, ["sync", "makers", ...extra], env);
        expect([busy.code, busy.err]).toEqual([1, expect.stringContaining("or stop it first")]);
      }

      db.exec(
        `INSERT INTO products (id, name, description, account_id, price) VALUES ('${uuid(4)}', 'Copper Kettle', 'Boils fast', 7, 40)`,
      );
      const kettle = await until("live insert", () =>
        products.getDoc(uuid(4)).then((d) => d ?? undefined),
      );
      expect(kettle).toMatchObject({ name: "Copper Kettle", price: 40, account_id: 7 });
      // Only one column changes; the others must survive, including joined text.
      db.exec(`UPDATE products SET price = 41.5 WHERE id = '${uuid(4)}'`);
      await until("live update", async () => (await products.getDoc(uuid(4)))?.["price"] === 41.5);
      expect((await products.search("boils")).hits.map((h) => h.id)).toEqual([uuid(4)]);
      db.exec(`UPDATE products SET deleted_at = '2026-05-05 00:00:00' WHERE id = '${uuid(1)}'`);
      await until("live soft delete", async () => (await products.getDoc(uuid(1))) === null);
      db.exec(`DELETE FROM products WHERE id = '${uuid(3)}'`);
      await until("live delete", async () => (await products.getDoc(uuid(3))) === null);

      // PostgreSQL leaves large unchanged values out of a change. Neither half of a joined field
      // nor a row the index does not hold may stop the stream.
      const big = Array.from({ length: 4000 }, () => Math.random().toString(36)).join(" ");
      db.exec(
        `INSERT INTO notes_big VALUES ('N1', 'Long read', 'intro', '${big} zymurgy', NULL), ('N2', 'Hidden read', 'x', '${big} quokka', '2026-01-01 00:00:00')`,
      );
      const found = async (q: string) => (await client.search("notes_big", q)).total_hits;
      await until("large insert", async () => (await found("zymurgy")) === 1);
      db.exec(`UPDATE notes_big SET intro = 'preamble' WHERE id = 'N1'`);
      await until(
        "joined update beside a large value",
        async () => (await found("preamble")) === 1,
      );
      expect(await found("zymurgy")).toBe(1);
      db.exec(`UPDATE notes_big SET deleted_at = NULL WHERE id = 'N2'`);
      await until("undelete with a large value", async () => (await found("quokka")) === 1);
      db.exec(`TRUNCATE TABLE notes_big`);
      await until("truncate", async () => (await found("")) === 0);

      // Emptying a table whose name merely starts with an indexed one's leaves that index alone.
      const log2 = pg ? '"products log"' : "`products log`";
      db.exec(`CREATE TABLE ${log2} (id int PRIMARY KEY)`);
      db.exec(`TRUNCATE TABLE ${log2}`);
      db.exec(`UPDATE products SET price = 42 WHERE id = '${uuid(4)}'`);
      await until(
        "the next change",
        async () => (await products.getDoc(uuid(4)))?.["price"] === 42,
      );

      // The polled query notices a change on the joined table.
      db.exec(`UPDATE makers SET title = 'Zenith Kilns' WHERE id = 1`);
      await until(
        "polled join",
        async () => (await client.search("notes_by_maker", "zenith")).total_hits === 1,
      );
      await expect(products.upsert({ id: "x", name: "y" })).rejects.toThrow(
        "filled from its database",
      );

      db.exec("INSERT INTO notes_big VALUES ('N3', 'Short lived', 'x', 'y', NULL)");
      await until("a row to lose", async () => (await found("lived")) === 1);

      const saved = path.join(dir, "..", `saved-${label}`);
      expect(run(dir, ["backup", saved, "products"]).err).toBe("");

      // Changes made while the server is down are applied when it returns.
      serve?.kill("SIGTERM");
      await until("serve to stop", async () => serve?.exitCode !== null || serve.signalCode);
      db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(5)}', 'Offline Ladle')`);
      db.exec(`DELETE FROM products WHERE id = '${uuid(4)}'`);
      // Without this file the changes since are unknown, so this start must fill again.
      fs.rmSync(path.join(dir, "talonsearch-data", ".products.fill"));
      // A followed table may have been emptied meanwhile, which must not stop the fill.
      db.exec("DELETE FROM notes_big");
      fs.rmSync(path.join(dir, "talonsearch-data", ".notes_big.fill"));
      await startServe();
      // The stream repeats the row's insert before its delete.
      await until("the lost row to go", async () => (await found("lived")) === 0);
      await until("offline insert", async () => (await products.getDoc(uuid(5))) !== null);
      await until("offline delete", async () => (await products.getDoc(uuid(4))) === null);
      expect(log).toContain("`products` filled from");
      expect(fs.readFileSync(path.join(dir, "talonsearch-data", ".products.fill"), "utf8")).toMatch(
        /^[0-9a-f]{16} [0-9a-f]{16}$/,
      );

      // A restored copy is older than the position that the changes are followed from.
      serve?.kill("SIGTERM");
      await until("stop to restore", async () => serve?.exitCode !== null || serve.signalCode);
      expect(run(dir, ["restore", "products", saved, "--force"]).code).toBe(0);
      expect(run(dir, ["search", "products", "ladle"]).json.total_hits).toBe(0);
      await serveWithoutDatabase("kettle");
      await startServe();
      await until(
        "the row since the backup",
        async () => (await products.getDoc(uuid(5))) !== null,
      );
      await until("the delete since it", async () => (await products.getDoc(uuid(4))) === null);

      if (pg) {
        // A slot recreated under the same name has lost the changes made in between.
        serve?.kill("SIGTERM");
        await until("second stop", async () => serve?.exitCode !== null || serve.signalCode);
        await until("slot release", async () => {
          db.exec("SELECT pg_drop_replication_slot('talonsearch')");
          return true;
        });
        db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(6)}', 'Gap Goblet')`);
        db.exec("SELECT pg_create_logical_replication_slot('talonsearch', 'pgoutput')");
        await startServe();
        expect((await products.getDoc(uuid(6)))?.["name"]).toBe("Gap Goblet");

        // A slot that falls too far behind is kept by PostgreSQL but can never be used again.
        serve?.kill("SIGTERM");
        await until("third stop", async () => serve?.exitCode !== null || serve.signalCode);
        db.exec("ALTER SYSTEM SET max_slot_wal_keep_size = '1MB'");
        db.exec("SELECT pg_reload_conf()");
        await until("the slot to be lost", async () => {
          db.exec("SELECT pg_logical_emit_message(false, 'x', 'y'), pg_switch_wal()");
          db.exec("CHECKPOINT");
          db.exec("SELECT 1 / count(*) FROM pg_replication_slots WHERE wal_status = 'lost'");
          return true;
        });
        db.exec("ALTER SYSTEM RESET max_slot_wal_keep_size");
        db.exec("SELECT pg_reload_conf()");
        db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(8)}', 'Distant Decanter')`);
        await startServe();
        expect((await products.getDoc(uuid(8)))?.["name"]).toBe("Distant Decanter");

        // The same while serving, without a restart.
        await until("slot drop under a live stream", async () => {
          db.exec("SELECT pg_terminate_backend(active_pid) FROM pg_replication_slots");
          db.exec("SELECT pg_drop_replication_slot('talonsearch')");
          return true;
        });
        db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(7)}', 'Lost Lantern')`);
        db.exec("SELECT pg_create_logical_replication_slot('talonsearch', 'pgoutput')");
        await until("the missed row", async () => (await products.getDoc(uuid(7))) !== null);
        expect(log).toContain("reading the tables again");
        expect(serve?.exitCode).toBeNull();
        expect((await products.getDoc(uuid(7)))?.["name"]).toBe("Lost Lantern");
      }

      if (!pg) {
        // The server may delete the change log that the saved position points into.
        serve?.kill("SIGTERM");
        await until("a stop", async () => serve?.exitCode !== null || serve.signalCode);
        db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(6)}', 'Purged Pitcher')`);
        db.exec("FLUSH BINARY LOGS");
        // It keeps a log that the old connection still reads, so ask until it lets go.
        await until("the purge", async () => {
          db.exec("PURGE BINARY LOGS BEFORE NOW() + INTERVAL 1 DAY");
          const logs = fs.readdirSync(path.join(tmpDir, `db-${label}`));
          return logs.filter((f) => /^bin\.\d+$/.test(f)).length === 1;
        });
        await startServe();
        await until("the purged row", async () => (await products.getDoc(uuid(6))) !== null);
        expect(log).toContain("deleted the binlog");
        // It follows once, after the server accepts, and not when the server refuses.
        expect(log.split("following changes").length).toBe(2);
        db.exec(`UPDATE products SET price = 3 WHERE id = '${uuid(6)}'`);
        await until(
          "a later change",
          async () => (await products.getDoc(uuid(6)))?.["price"] === 3,
        );
        expect(serve?.exitCode).toBeNull();
      }

      config.indexes.again = config.indexes.products;
      fs.writeFileSync(file, JSON.stringify(config));
      serve?.kill("SIGTERM");
      await until("final stop", async () => serve?.exitCode !== null || serve.signalCode);
      expect(run(dir, ["serve"], env).err).toContain("give one of them its own `slot`");

      // An index that comes back has missed what the others were told in the meantime.
      delete config.indexes.again;
      const { makers } = config.indexes;
      delete config.indexes.makers;
      fs.writeFileSync(file, JSON.stringify(config));
      await startServe();
      db.exec("INSERT INTO makers VALUES (2, 'Missed Mill')");
      db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(9)}', 'Passing Pan')`);
      await until("the change after it", async () => (await products.getDoc(uuid(9))) !== null);
      const stop = async (): Promise<void> => {
        serve?.kill("SIGTERM");
        await until("a stop", async () => serve?.exitCode !== null || serve.signalCode);
      };
      await stop();
      config.indexes.makers = makers;
      fs.writeFileSync(file, JSON.stringify(config));
      await startServe();
      expect((await client.search("makers", "mill")).total_hits).toBe(1);
      await stop();
      // It may also have been emptied. Files that are not the server's own stay.
      delete config.indexes.makers;
      fs.writeFileSync(file, JSON.stringify(config));
      const others = [".orders.manual.fill", ".orders.fill"].map((name) =>
        path.join(dir, "talonsearch-data", name),
      );
      others.forEach((f) => fs.writeFileSync(f, "mine"));
      await startServe();
      await stop();
      expect(others.map((f) => fs.readFileSync(f, "utf8"))).toEqual(["mine", "mine"]);
      db.exec("DELETE FROM makers");
      config.indexes.makers = makers;
      fs.writeFileSync(file, JSON.stringify(config));
      await startServe();
      expect((await client.search("makers", "")).total_hits).toBe(0);
      db.exec("INSERT INTO makers VALUES (2, 'Second Mill')");
      await until(
        "a new row",
        async () => (await client.search("makers", "mill")).total_hits === 1,
      );
      await stop();
      if (pg) {
        // Nor is it up to the position of a slot that it left, or of another publication, when it
        // comes back before the new one has read it.
        const point = (more: Record<string, string>): void => {
          config.indexes.makers = { ...makers, source: { ...makers.source, ...more } };
          fs.writeFileSync(file, JSON.stringify(config));
        };
        point({ slot: "Not-A-Slot" });
        expect(run(dir, ["serve"], env).err).toContain("slot");
        db.exec("INSERT INTO makers VALUES (3, 'Moved Mint')");
        point({});
        await startServe();
        expect(log).toContain("`makers` filled from");
        expect((await client.search("makers", "mint")).total_hits).toBe(1);
        await stop();
        point({ publication: "other" });
        expect(run(dir, ["serve"], env).err).toContain("need the same `publication`");
        point({});
      }

      // Sharing a connection must not lend one login's access to another index.
      config.indexes.makers.source.url = env.DATABASE_URL.replace("//app", "//intern");
      fs.writeFileSync(file, JSON.stringify(config));
      expect(run(dir, ["serve"], env).err).toContain("need the same `url`");
    }, 90_000);

    test.skipIf(pg)(
      "reads a table again when its columns have moved",
      async () => {
        db.exec(`CREATE TABLE kinds (id int PRIMARY KEY, title varchar(100), old char(3), alt varchar(100), c char(3), e enum('a','b'),
        s set('x','y'), bl blob, vb varbinary(9), bi binary(2), ti tinyint, sm smallint, me mediumint,
        bg bigint unsigned, de decimal(5,2), f float, d double, b bit(3), y year, da date, tm time(3),
        dt datetime(6), ts timestamp NULL, j json, lt longtext)`);
        const dir = project(`kinds-${label}`, {
          http: "none",
          http_unix: "s.sock",
          indexes: {
            kinds: {
              source: { url: "$DATABASE_URL", table: "kinds" },
            },
          },
        });
        const start = () => {
          let log = "";
          const env = { ...process.env, DATABASE_URL: db.url };
          const p = spawn(BIN, ["serve"], { cwd: dir, env });
          p.stderr.on("data", (c) => (log += String(c)));
          serve = p;
          return { p, log: () => log };
        };
        const found = async (q: string): Promise<boolean> => {
          const url = `http://localhost/indexes/kinds/search?q=${q}`;
          const r = await fetch(url, { unix: path.join(dir, "s.sock") });
          return r.ok && ((await r.json()) as { total_hits: number }).total_hits === 1;
        };
        const one = start();
        await until(one.log, async () => one.log().includes("following changes"));
        // As many columns as before, in other places. The row is the first change since the start.
        db.exec("ALTER TABLE kinds DROP COLUMN old, ADD COLUMN note text");
        db.exec("INSERT INTO kinds (id, title, note) VALUES (1, 'First', 'new')");
        await until(one.log, () => found("first"));
        const drifts = () => one.log().split("schema drift detected on shop.kinds").length - 1;
        expect(drifts()).toBe(1);
        // No type is taken for another one.
        db.exec(`INSERT INTO kinds VALUES (2, 'Second', 'alt', 'abc', 'a', 'x,y', 'bl', 'vb', 'bi', 1, 2, 3, 4,
        5.25, 6.5, 7.5, b'101', 2026, '2026-12-23', '10:11:12.5', '2026-12-23 10:11:12.5',
        '2026-12-23 10:11:12', '{"a":1}', 'long', 'note')`);
        await until(one.log, () => found("second"));
        expect(drifts()).toBe(1);
        const end = async (p: typeof one.p) => {
          const gone = new Promise((done) => p.once("exit", done));
          p.kill("SIGTERM");
          await gone;
        };
        await end(one.p);
        // A row from before the next change is still to be read when `serve` knows only the new columns.
        db.exec("INSERT INTO kinds (id, title) VALUES (3, 'Third')");
        db.exec("ALTER TABLE kinds MODIFY ti bigint");
        db.exec("INSERT INTO kinds (id, title) VALUES (4, 'Fourth')");
        const two = start();
        await until(two.log, async () => (await found("third")) && found("fourth"));
        db.exec("INSERT INTO kinds (id, title) VALUES (5, 'Fifth')");
        await until(two.log, () => found("fifth"));
        await end(two.p);
      },
      60_000,
    );
  });
}

if (PG_BIN) {
  let dir = "";
  databaseSuite(
    "PostgreSQL",
    async (d) => {
      dir = d;
      const port = await freePort();
      pgInit(dir, port);
      pgCtl(dir, "start");
      pgRun("createdb", ["-h", "127.0.0.1", "-p", String(port), "-U", "app", "shop"]);
      const url = `postgres://app@127.0.0.1:${port}/shop`;
      return { url, exec: (sql) => void pgRun("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]) };
    },
    () => pgCtl(dir, "-m", "immediate", "stop"),
  );
}

describe.skipIf(!PG_BIN)("PostgreSQL failover", () => {
  const started: string[] = [];
  const holders: ChildProcess[] = [];
  // Also after a scenario that failed before it had everything.
  afterAll(() => {
    holders.forEach((p) => p.kill("SIGKILL"));
    started.forEach((dir) => pgCtl(dir, "-m", "immediate", "stop"));
  });

  /** Two search servers follow one database through an address that moves to the new primary. */
  async function scenario(label: string, loseChanges: boolean) {
    const [portA, portB, front] = [await freePort(), await freePort(), await freePort()];
    const node = (port: number) => ({
      dir: path.join(tmpDir, `ha-${label}-${port}`),
      // Not a blocking call: a server that stops first sends its last changes through `proxy`.
      async ctl(...args: string[]) {
        const all = ["-D", this.dir, "-l", `${this.dir}.log`, "-w", ...args];
        const p = spawn(path.join(PG_BIN ?? "", "pg_ctl"), all, { stdio: "ignore" });
        if ((await new Promise((done) => p.on("close", done))) !== 0) {
          const log = fs.readFileSync(`${this.dir}.log`, "utf8");
          throw new Error(`pg_ctl ${args.join(" ")}: ${log.slice(-2000)}`);
        }
      },
      sql: (q: string) =>
        pgRun("psql", [
          `postgres://app@127.0.0.1:${port}/postgres`,
          "-qAtv",
          "ON_ERROR_STOP=1",
          "-c",
          q,
        ]),
    });
    const [a, b] = [node(portA), node(portB)];
    pgInit(
      a.dir,
      portA,
      "hot_standby_feedback=on\nsync_replication_slots=on\nwal_keep_size=64MB\n",
    );
    started.push(a.dir);
    await a.ctl("start");
    a.sql("CREATE TABLE t (id int PRIMARY KEY, title text)");
    a.sql("INSERT INTO t VALUES (1, 'First')");
    const conn = `host=127.0.0.1 port=${portA} user=app dbname=postgres`;
    pgRun("pg_basebackup", ["-D", b.dir, "-d", conn, "-R", "-C", "-S", "standby", "-c", "fast"]);
    fs.appendFileSync(path.join(b.dir, "postgresql.conf"), `port=${portB}\n`);
    started.push(b.dir);
    await b.ctl("start");

    let target = portA;
    const open = new Set<net.Socket>();
    const proxy = net.createServer((c) => {
      const up = net.connect(target, "127.0.0.1");
      for (const [x, y] of [
        [c, up],
        [up, c],
      ] as const) {
        open.add(x);
        x.on("error", () => y.destroy());
        x.on("close", () => {
          open.delete(x);
          y.destroy();
        });
        x.pipe(y);
      }
    });
    await new Promise<void>((done) => proxy.listen(front, "127.0.0.1", done));

    const servers = await Promise.all(
      ["one", "two"].map(async (name) => {
        const port = await freePort();
        const dir = project(`ha-${label}-${name}`, {
          http: `127.0.0.1:${port}`,
          indexes: { t: { source: { url: "$DATABASE_URL", table: "t", slot: `slot_${name}` } } },
        });
        const env = { DATABASE_URL: `postgres://app@127.0.0.1:${front}/postgres?sslmode=disable` };
        const s = {
          dir,
          log: "",
          proc: undefined as ChildProcess | undefined,
          start() {
            s.log = "";
            s.proc = spawn(BIN, ["serve"], { cwd: dir, env: { ...process.env, ...env } });
            s.proc.stderr?.on("data", (c) => (s.log += String(c)));
          },
          hits: async (q: string) =>
            (await new TalonHttpClient({ baseUrl: `http://127.0.0.1:${port}` }).search("t", q))
              .total_hits,
          stale: async () => {
            const r = await fetch(`http://127.0.0.1:${port}/health`);
            return ((await r.json()) as { stale?: string[] }).stale ?? [];
          },
        };
        return s;
      }),
    );
    const both = (what: string, ok: (s: (typeof servers)[number]) => Promise<boolean>) =>
      Promise.all(
        servers.map((s, i) =>
          until(
            () => `${what} on server ${i}: ${s.log}`,
            () => ok(s),
          ),
        ),
      );
    /** Stops a server and keeps its slot busy, so that it cannot follow when it starts again. */
    const hold = async (s: (typeof servers)[number] | undefined, slot: string) => {
      const old = s?.proc;
      old?.kill("SIGKILL");
      await until("the kill", async () => old?.signalCode !== null);
      const holder = spawn(path.join(PG_BIN ?? "", "pg_recvlogical"), [
        ...["-d", `postgres://app@127.0.0.1:${portA}/postgres`, "-S", slot, "--start"],
        ...["-f", "/dev/null", "-o", "proto_version=1", "-o", "publication_names=talonsearch"],
      ]);
      holders.push(holder);
      await until(
        "the slot to be held",
        async () =>
          a.sql(`SELECT active FROM pg_replication_slots WHERE slot_name='${slot}'`) === "t",
      );
      return holder;
    };
    try {
      servers.forEach((s) => s.start());
      await both("the first fill", async (s) => (await s.stale()).length === 0);
      a.sql("INSERT INTO t VALUES (2, 'Second')");
      await both("a live change", async (s) => (await s.hits("second")) === 1);
      if (!loseChanges) {
        // A routine restart ends the stream politely, which must not end `serve`.
        await a.ctl("-m", "fast", "restart");
        a.sql("INSERT INTO t VALUES (5, 'Fifth')");
        await both("a change after a restart", async (s) => (await s.hits("fifth")) === 1);
        for (const s of servers) {
          expect(s.proc?.exitCode).toBeNull();
        }

        // While something else holds its slot, a server is behind and says so.
        const [, two] = servers;
        const holder = await hold(two, "slot_two");
        two?.start();
        await until("a longer wait", async () => two?.log.includes("trying again in 4s"));
        expect(await two?.stale()).toEqual(["t"]);
        expect(two?.log).not.toContain("following changes");
        holder.kill("SIGKILL");
        await both("both to follow again", async (s) => (await s.stale()).length === 0);
      }

      // PostgreSQL copies slots after a pause that grows to 30 seconds while nothing changes.
      await until(
        "the slots to reach the standby",
        async () => {
          a.sql("SELECT pg_log_standby_snapshot()");
          return (
            b.sql("SELECT count(*) FROM pg_replication_slots WHERE synced AND NOT temporary") ===
            "2"
          );
        },
        60,
      );
      const caughtUp = () => {
        const at = a.sql("SELECT pg_current_wal_lsn()");
        return until(
          "the standby to catch up",
          async () => b.sql(`SELECT pg_last_wal_replay_lsn() >= '${at}'`) === "t",
        );
      };
      await caughtUp();

      if (loseChanges) {
        // This change reaches the search servers but never the standby.
        // One server gets it by reading the table, while its saved position stays where it was.
        const [one] = servers;
        const holder = await hold(one, "slot_one");
        await caughtUp();
        await b.ctl("-m", "fast", "stop");
        a.sql("INSERT INTO t VALUES (3, 'Phantom')");
        fs.rmSync(path.join(one?.dir ?? "", "talonsearch-data", ".t.fill"));
        one?.start();
        await both("the change that will be lost", async (s) => (await s.hits("phantom")) === 1);
        holder.kill("SIGKILL");
      }
      await a.ctl("-m", "immediate", "stop");
      await both("noticing", async (s) => (await s.stale()).includes("t"));
      // One server restarts while no database is there. Both keep answering.
      const old = servers[0]?.proc;
      old?.kill("SIGKILL");
      await until("the kill", async () => old?.signalCode !== null);
      servers[0]?.start();
      await both("answering without a database", async (s) => (await s.hits("second")) === 1);

      if (loseChanges) {
        await b.ctl("start");
      }
      target = portB;
      // Until it is promoted, the standby must not be taken for the primary.
      await Bun.sleep(1500);
      expect(await servers[1]?.stale()).toEqual(["t"]);
      await b.ctl("promote");
      b.sql("INSERT INTO t VALUES (4, 'Fourth')");
      await both("the new primary", async (s) => (await s.hits("fourth")) === 1);
      await both("health", async (s) => (await s.stale()).length === 0);
      for (const s of servers) {
        expect(await s.hits("phantom")).toBe(0);
        expect(s.log.includes("lost changes this index already had")).toBe(loseChanges);
        expect(s.log.includes("reading the tables again")).toBe(loseChanges);
      }
    } finally {
      servers.forEach((s) => s.proc?.kill("SIGKILL"));
      open.forEach((s) => s.destroy());
      proxy.close();
    }
  }

  // Each scenario has its own servers, ports and folders, and spends most of its time waiting.
  test.concurrent(
    "two servers keep answering and carry on where they were",
    () => scenario("clean", false),
    150_000,
  );

  test.concurrent(
    "changes the failover lost disappear from the index",
    () => scenario("lost", true),
    150_000,
  );
});

describe.skipIf(!PG_BIN)("talonsearch-pg-cdc", () => {
  test("waits for a starting server, and stops when its slot is replaced", async () => {
    const dir = path.join(tmpDir, "db-follower");
    const port = await freePort();
    pgInit(dir, port);
    const url = `postgres://app@127.0.0.1:${port}/postgres`;
    const exec = (sql: string) => pgRun("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]);
    const mapping = path.join(tmpDir, "follower.json");
    fs.writeFileSync(
      mapping,
      JSON.stringify({ schema: "public", table: "t", id_col: "id", title_col: "title" }),
    );
    let follower: ChildProcess | null = null;
    try {
      pgCtl(dir, "start");
      exec("CREATE TABLE t (id int PRIMARY KEY, title text)");
      exec("INSERT INTO t VALUES (1, 'First')");
      exec("CREATE PUBLICATION p FOR TABLE t");
      pgCtl(dir, "-m", "fast", "stop");

      let log = "";
      follower = spawn(path.join(path.dirname(BIN), "talonsearch-pg-cdc"), [
        ...["--url", url, "--slot", "s", "--publication", "p", "--mapping", mapping],
        ...["--index-dir", path.join(tmpDir, "follower-index")],
        ...["--create-slot", "--backfill", "--print-ready"],
      ]);
      follower.stdout?.on("data", (c) => (log += String(c)));
      follower.stderr?.on("data", (c) => (log += String(c)));
      await until("a refused connection", async () => log.includes("reconnecting"));
      pgCtl(dir, "start");
      await until("the stream", async () => log.includes("READY"));

      await until("the slot to be dropped", async () => {
        exec("SELECT pg_terminate_backend(active_pid) FROM pg_replication_slots");
        exec("SELECT pg_drop_replication_slot('s')");
        return true;
      });
      exec("INSERT INTO t VALUES (2, 'Missed')");
      exec("SELECT pg_create_logical_replication_slot('s', 'pgoutput')");
      await until("the follower to stop", async () => follower?.exitCode !== null);
      expect(follower.exitCode).not.toBe(0);
      expect(log).toContain("changes were missed");

      // Starting again with the saved position must not hide the gap either.
      const again = spawnSync(
        path.join(path.dirname(BIN), "talonsearch-pg-cdc"),
        [
          ...["--url", url, "--slot", "s", "--publication", "p", "--mapping", mapping],
          ...["--index-dir", path.join(tmpDir, "follower-index")],
        ],
        { encoding: "utf8", timeout: 10_000 },
      );
      expect(again.stderr).toContain("changes were missed");
    } finally {
      follower?.kill("SIGKILL");
      pgCtl(dir, "-m", "immediate", "stop");
    }
  }, 60_000);
});

if (MARIADB_DIR) {
  let server: ChildProcess | null = null;
  databaseSuite(
    "MariaDB",
    async (dir) => {
      const port = await freePort();
      const sock = `${dir}.sock`;
      const install = spawnSync(
        path.join(MARIADB_DIR, "scripts/mariadb-install-db"),
        [
          "--no-defaults",
          `--basedir=${MARIADB_DIR}`,
          `--datadir=${dir}`,
          "--auth-root-authentication-method=normal",
        ],
        { encoding: "utf8" },
      );
      if (install.status !== 0) {
        throw new Error(install.stderr);
      }
      server = spawn(
        path.join(MARIADB_DIR, "bin/mariadbd"),
        [
          "--no-defaults",
          `--basedir=${MARIADB_DIR}`,
          `--datadir=${dir}`,
          `--port=${port}`,
          `--socket=${sock}`,
          "--bind-address=127.0.0.1",
          "--log-bin=bin",
          "--binlog-format=ROW",
          "--server-id=1",
        ],
        { stdio: "ignore" },
      );
      const sql = (text: string, db: string[] = ["shop"]) => {
        const r = spawnSync(
          path.join(MARIADB_DIR, "bin/mariadb"),
          ["--no-defaults", "-uroot", `--socket=${sock}`, ...db, "-e", text],
          { encoding: "utf8" },
        );
        if (r.status !== 0) {
          throw new Error(r.stderr);
        }
      };
      await until("mariadbd", async () => {
        sql(
          "CREATE DATABASE IF NOT EXISTS shop; CREATE USER IF NOT EXISTS app@'127.0.0.1' IDENTIFIED BY 'pw'; GRANT ALL ON *.* TO app@'127.0.0.1';",
          [],
        );
        return true;
      });
      return { url: `mysql://app:pw@127.0.0.1:${port}/shop?sslmode=disable`, exec: (t) => sql(t) };
    },
    () => server?.kill("SIGKILL"),
  );
}
