// Tests the `talonsearch` command without a database.
import { describe, expect, test } from "bun:test";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { TalonHttpClient } from "../src/http.ts";
import { TalonNativeIndex } from "../src/native-bun.ts";
import { addressOf } from "./address.ts";
import { BIN, exe, project, run, until } from "./cli.ts";

describe("backup and restore", () => {
  const config = {
    data_dir: "data",
    http: "none",
    http_unix: "s.sock",
    indexes: { notes: { language: "none" }, other: {} },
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

  test("saves no file that has changed since it was written", () => {
    const dir = project("backup-changed", config);
    fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 500, "good"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    const data = path.join(dir, "data/notes");
    const index = TalonNativeIndex.open(data);
    index.flush();
    index.close();
    const segments = fs.readdirSync(data).filter((name) => name.startsWith("seg_"));
    const size = (name: string) => fs.statSync(path.join(data, name, "postings.bin")).size;
    const segment = segments.toSorted((a, b) => size(b) - size(a))[0]!;
    const damage = (file: string) => {
      const place = path.join(data, segment, file);
      const right = fs.readFileSync(place);
      const wrong = Buffer.from(right);
      wrong[wrong.length >> 1]! ^= 1;
      fs.writeFileSync(place, wrong);
      return () => fs.writeFileSync(place, right);
    };
    for (const file of ["postings.bin", "docstore.bin", "roaring.bin"]) {
      const repair = damage(file);
      const failed = run(dir, ["backup", "saved", "notes"]);
      expect([failed.code, failed.err]).toEqual([1, expect.stringContaining(`${file} is damaged`)]);
      expect(run(dir, ["list-backups", "saved"]).json.backups).toEqual([]);
      repair();
    }
    expect(run(dir, ["backup", "saved", "notes"]).code).toBe(0);
    // Its hash is known from the last backup, unless the file has another time.
    damage("postings.bin");
    expect(run(dir, ["backup", "saved", "notes"]).err).toContain("postings.bin is damaged");
    expect(run(dir, ["restore", "notes", "saved", "--force"]).code).toBe(0);
    expect(total(dir, "good")).toBe(499);
  });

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
    expect(run(dir, ["backup", "s3://bucket"]).err).toContain("a tool such as rclone");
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
    refused("2099-01-01T00-00-00.000Z.json", good, "it is the one of `notes` from");
    fs.rmSync(path.join(lists, "2099-01-01T00-00-00.000Z.json"));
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

  test("orders names with and without milliseconds by their time", () => {
    const dir = project("backup-names", config);
    const lists = path.join(dir, "saved/indexes/notes");
    const names = ["2026-01-01T00-00-00Z", "2026-01-01T00-00-00.500Z", "2026-01-01T00-00-01Z"];
    for (const [i, name] of names.entries()) {
      fs.writeFileSync(path.join(dir, "a.jsonl"), rows(1, 3 + i, "word"));
      expect(run(dir, ["import", "notes", "a.jsonl", "--replace"]).code).toBe(0);
      const { at } = run(dir, ["backup", "saved", "notes"]).json.backups[0];
      // As if it had been made at another time.
      const list = JSON.parse(fs.readFileSync(path.join(lists, `${at}.json`), "utf8"));
      list.backup.at = name;
      list.sha256 = new Bun.CryptoHasher("sha256")
        .update(JSON.stringify(list.backup))
        .digest("hex");
      fs.rmSync(path.join(lists, `${at}.json`));
      fs.writeFileSync(path.join(lists, `${name}.json`), JSON.stringify(list));
    }
    const listed = () =>
      run(dir, ["list-backups", "saved"]).json.backups.map((b: { at: string }) => b.at);
    expect(listed()).toEqual(names);
    for (const [at, documents] of [
      ["2026-01-01T00-00-00.123Z", 2],
      ["2026-01-01T00-00-00.500Z", 3],
      ["2026-01-01T00-00-00Z", 3],
      ["2026-01-01T00-00-01.000Z", 4],
      ["2026-01-01", 4],
    ] as const) {
      const r = run(dir, ["restore", "notes", "saved", "--force", "--at", at]);
      expect([at, r.code, r.json?.documents]).toEqual([at, 0, documents]);
    }
    fs.rmSync(path.join(lists, `${names[2]}.json`));
    expect(run(dir, ["restore", "notes", "saved", "--force"]).json.documents).toBe(3);
    expect(run(dir, ["backup", "saved", "notes", "--keep", "2"]).code).toBe(0);
    expect(listed()).toEqual([names[1], expect.any(String)]);
  }, 60_000);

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
    // Two segments can have the same dictionary, which is stored once.
    const sizes = new Map<string, number>();
    for (const [name, f] of files) {
      const { file, data, raw } = read(f);
      const original = fs.readFileSync(path.join(dir, "data/notes", name));
      expect([name, original.equals(raw), f.size]).toEqual([name, true, raw.length]);
      expect([name, f.packed ?? f.size]).toEqual([name, data.length]);
      if (f.packed !== undefined) {
        expect(f.packed).toBeLessThanOrEqual(f.size * 0.9);
      }
      sizes.set(file, data.length);
    }
    expect(one).toMatchObject({
      stored_bytes: [...sizes.values()].reduce((s, n) => s + n, 0),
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
    const save = (language: string): void =>
      fs.writeFileSync(
        path.join(dir, "talonsearch.json"),
        JSON.stringify({ ...config, indexes: { notes: { language } } }),
      );
    save("english");
    expect(run(dir, ["restore", "notes", "saved", "--force"]).err).toContain(
      "made with a different setting `language`",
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
            fields: {
              sku: "text_id",
              name: "title",
              summary: "text",
              notes: "text",
              price: "keep",
            },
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
    const hit = run(dir, ["search", "products", "@text camping"]).json.hits[0];
    expect(hit.id).toBe("m-1");
    expect(hit.doc.price).toBe("12.50");
    expect(run(dir, ["ids", "products", "mug | plate"]).out.split("\n").toSorted()).toEqual([
      "",
      "m-1",
      "p-1",
    ]);
    const one = run(dir, ["ids", "products", "mug | plate", "--limit", "1"]);
    expect([one.code, one.out.length, one.err]).toEqual([0, 4, expect.stringContaining("1 of 2")]);
    const asked = '{"q":"camping","weights":{"name":0}}';
    expect(run(dir, ["ids", "products", "--request", "-"], {}, asked).out).toBe("m-1\n");

    fs.writeFileSync(path.join(dir, "p.jsonl"), '{"sku":"m-1","name":"Enamel Mug XL"}\n');
    expect(run(dir, ["import", "products", "p.jsonl", "--replace"]).json).toEqual({
      index: "products",
      written: 1,
      unchanged: 0,
      deleted: 1,
    });
    const packed = Bun.zstdCompressSync("sku,name\nk-1,Kettle\n");
    fs.writeFileSync(path.join(dir, "k.csv.zst"), packed);
    expect(run(dir, ["import", "products", "k.csv.zst"]).json.written).toBe(1);
    expect(run(dir, ["search", "products", "kettle"]).json.hits[0].id).toBe("k-1");
    fs.writeFileSync(path.join(dir, "cut.jsonl.zst"), packed.subarray(0, -3));
    expect(run(dir, ["import", "products", "cut.jsonl.zst"]).code).toBe(1);
    fs.writeFileSync(path.join(dir, "lost.jsonl.zst"), "");
    const replace = ["import", "products", "lost.jsonl.zst", "--replace", "--allow-empty"];
    expect(run(dir, replace).err).toContain("not packed with zstd");
    expect(run(dir, ["search", "products", "kettle"]).json.total_hits).toBe(1);
    fs.writeFileSync(path.join(dir, "bad.jsonl"), '{"sku":"a"}\n{"sku":"b","nam":"x"}\n');
    const bad = run(dir, ["import", "products", "bad.jsonl"]);
    expect(bad.code).toBe(1);
    expect(bad.err).toContain("bad.jsonl line 2: document");
    expect(bad.err).toContain("did you mean `name`");
    expect(run(dir, ["check"]).json.ok).toBe(true);
    expect(run(dir, ["sync"]).err).toContain("no index in the config has a `source`");
    expect(run(dir, ["search", "nope", "x"]).err).toContain("no index `nope`");
  });

  test("import validates a complete JSON list before replacing a repeated ID", () => {
    const dir = project("json-parts", { data_dir: "data", indexes: { notes: {} } });
    const file = path.join(dir, "list.json.zst");
    const prefix = '[{"id":1,"title":"first"}' + " ".repeat(32 * 1024 * 1024) + ",\n  ";
    const write = (last: string) => fs.writeFileSync(file, Bun.zstdCompressSync(prefix + last));
    const args = ["import", "notes", "list.json.zst"];
    write('{"id":1,"title":"last"}]');
    expect(run(dir, args).code).toBe(0);
    for (const extra of [[], ["--replace"]]) {
      write('{"id":1,"title":"changed"},{}]');
      expect(run(dir, [...args, ...extra]).err).toContain("document 3");
      expect(run(dir, ["search", "notes", "last"]).json.total_hits).toBe(1);
    }
  });

  test("import reports a bad list on stdin without writing its prefix", () => {
    const dir = project("json-stdin", { data_dir: "data", indexes: { notes: {} } });
    const r = run(dir, ["import", "notes", "-"], {}, '[{"id":1,"title":"first"},{}]\n');
    expect([r.code, r.err]).toEqual([1, expect.stringContaining("line 1: document 2")]);
    expect(run(dir, ["search", "notes", "first"]).json.total_hits).toBe(0);
  });

  test("a JSON array that is broken near its end changes nothing", () => {
    const dir = project("json-array", { data_dir: "data", indexes: { notes: {} } });
    const array = JSON.stringify(
      Array.from({ length: 60_000 }, (_, i) => ({ id: i + 1, title: `Note ${i + 1}` })),
    );
    const total = (): number => run(dir, ["search", "notes", "note"]).json.total_hits;
    fs.writeFileSync(path.join(dir, "a.json"), array);
    expect(run(dir, ["import", "notes", "a.json"]).json.written).toBe(60_000);
    const other = array.replaceAll("Note", "Other");
    for (const [broken, why] of [
      [other.slice(0, -2), "invalid JSON array"],
      [`${other.slice(0, -1)},{"title":"x"}]`, "document 60001"],
    ] as const) {
      fs.writeFileSync(path.join(dir, "b.json"), broken);
      for (const replace of [[], ["--replace"]]) {
        const r = run(dir, ["import", "notes", "b.json", ...replace]);
        expect([r.code, r.err]).toEqual([1, expect.stringContaining(why)]);
        expect(total()).toBe(60_000);
      }
    }
  }, 60_000);

  test("refuses to run on settings the index was not built with", () => {
    const dir = project("changed", { indexes: { a: {} } });
    fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"x"}\n');
    expect(run(dir, ["import", "a", "a.jsonl"]).code).toBe(0);
    project("changed", { indexes: { a: { language: "none" } } });
    expect(run(dir, ["import", "a", "a.jsonl"]).err).toContain(
      "built with a different setting `language`",
    );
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
    const dir = project("request", {
      data_dir: "./data",
      http: "127.0.0.1:0",
      indexes: {
        plain: {},
        listed: {
          fields: {
            sku: "text_id",
            name: "title",
            account: "customer",
            status: "filter",
            price: "keep",
          },
        },
      },
    });
    const save = (name: string, rows: unknown[]) =>
      fs.writeFileSync(path.join(dir, name), rows.map((r) => JSON.stringify(r)).join("\n"));
    const ids = Array.from({ length: 30 }, (_, i) => i + 1);
    const status = (i: number) => (i % 3 === 0 ? "old" : "active");
    save(
      "plain.jsonl",
      ids.map((id) => ({ id, title: `mug ${id}`, body: "tin" })),
    );
    save(
      "listed.jsonl",
      ids.map((i) => ({
        sku: `m-${i}`,
        account: i % 2,
        status: status(i),
        name: `mug ${i}`,
        price: i / 4,
      })),
    );
    for (const index of ["plain", "listed"]) {
      expect(run(dir, ["import", index, `${index}.jsonl`]).code).toBe(0);
    }
    const bodies: Record<string, string[]> = {
      plain: [
        '{"q":"mug"}',
        '{"q":"tin","highlight":true,"include_docs":true,"offset":2,"sort":"-id"}',
        '{"query":{"kind":"infix","needle":"mu"},"explain":true}',
        '{"q":"mug","limt":3}',
        '{"limit":3}',
        '{"q":',
        "",
      ],
      listed: [
        '{"q":"mug","filter":{"status":"active"},"facets":["status"],"need_exact_total":true,"limit":3}',
        '{"q":"mug","unset_filters":["account"]}',
        '{"q":"@name mug","filter":{"account":1},"include_docs":true}',
        '{"q":"mug","filter":{"acount":1}}',
        '{"q":"mug","filter":{"account":null}}',
      ],
    };
    const server = spawn(BIN, ["serve"], { cwd: dir, stdio: ["ignore", "ignore", "pipe"] });
    try {
      const http = await addressOf(server);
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

  test("an option that the command does not use is refused", () => {
    const dir = project("wrong-option", { indexes: { a: {} } });
    fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"x"}\n');
    for (const [words, why] of [
      [["restore", "a", "saved", "--keep", "3"], "`talonsearch restore` does not take --keep"],
      [["backup", "saved", "--at=2026"], "`talonsearch backup` does not take --at"],
      [["search", "a", "--limit=-1"], '--limit needs a whole number at least 0, got "-1"'],
      [["backup", "saved", "--keep", "0"], '--keep needs a whole number above 0, got "0"'],
      [["check", "--limit", "3"], "only works with `talonsearch search`"],
      [["sync", "--force"], "only works with `talonsearch init` and `talonsearch restore`"],
      [["import", "a", "a.jsonl", "--allow-empty"], "only together with --replace"],
      [["serve", "a"], "takes no names"],
      [["--rebuild"], "--rebuild needs a command: `talonsearch sync`"],
      [["--request=q.json"], "--request needs a command: `talonsearch search`"],
      [["--force", "--config", "x"], "`talonsearch init` or `talonsearch restore`"],
    ] as const) {
      const r = run(dir, [...words]);
      expect([r.code, r.out, r.err]).toEqual([1, "", expect.stringContaining(why)]);
    }
    expect(fs.existsSync(path.join(dir, "talonsearch-data"))).toBe(false);
    const help = run(dir, []);
    expect([help.code, help.out]).toEqual([0, expect.stringContaining("USAGE:")]);
    expect(run(dir, ["--keep", "3", "--help"])).toEqual(help);
    expect(run(dir, ["check", "--keep", "3", "--help"]).out).toContain("talonsearch check");
  });

  test("--help after a command prints its part of the whole help, and an example that runs", () => {
    const fields = { title: "title", status: "filter" };
    const dir = project("help", { indexes: { products: { fields } } });
    const help = (...words: string[]): string => run(dir, [...words, "--help"]).out;
    const whole = help();
    expect(run(dir, []).out).toBe(whole);
    expect(help("nonsense")).toBe(whole);
    const flags = (text: string) => [...text.matchAll(/^ {2}(--[a-z-]+)/gm)].map((m) => m[1]);
    const own: Record<string, string[]> = {
      init: ["--url", "--force"],
      check: [],
      import: ["--replace", "--allow-empty"],
      "index-site": [
        "--out",
        "--base-url",
        "--exclude",
        "--language",
        "--sections",
        "--no-sections",
        "--ndjson",
        "--json",
      ],
      export: ["--force"],
      bundle: ["--out"],
      sync: ["--rebuild", "--allow-empty"],
      serve: [],
      search: ["--limit", "--request"],
      ids: ["--limit", "--request"],
      upgrade: [],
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
    fs.mkdirSync(path.join(dir, "public"), { recursive: true });
    fs.writeFileSync(
      path.join(dir, "public/index.html"),
      "<title>Docs</title><main><p>Hello</p></main>",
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
      results[command] = command === "ids" ? r.stdout : JSON.parse(r.stdout);
    }
    expect(help("import")).toContain("values to keep come back as text");
    expect(help("search")).not.toContain("--replace");
    expect(help("restore")).toContain("restore: replace an existing index");
    expect(help("restore")).not.toContain("init: replace");
    if (process.platform !== "win32") {
      expect(results["search"]).toMatchObject({ hits: [{ id: 1 }], total_hits: 1 });
      expect(results["ids"]).toBe("1\n2\n");
    }
  });

  test("bundle is create-only and refuses existing files, symlinks, and source-index paths", () => {
    const dir = project("bundle-create-only", { data_dir: "data", indexes: { docs: {} } });
    fs.writeFileSync(path.join(dir, "docs.jsonl"), '{"id":1,"title":"Public docs"}\n');
    expect(run(dir, ["import", "docs", "docs.jsonl"]).code).toBe(0);

    const out = path.join(dir, "docs.tsb");
    const ok = run(dir, ["bundle", "docs", out]);
    expect([ok.code, ok.err]).toEqual([0, ""]);
    const firstBytes = fs.readFileSync(out);

    // Existing file is refused and untouched.
    const dup = run(dir, ["bundle", "docs", out]);
    expect(dup.code).toBe(1);
    expect(dup.err).toContain("already exists");
    expect(fs.readFileSync(out)).toEqual(firstBytes);

    // --force is not accepted on create-only `bundle`.
    const forced = run(dir, ["bundle", "docs", out, "--force"]);
    expect(forced.code).toBe(1);
    expect(fs.readFileSync(out)).toEqual(firstBytes);

    // Paths inside the source index directory are refused.
    const walTarget = path.join(dir, "data", "docs", "l0.wal");
    const walBefore = fs.readFileSync(walTarget);
    const inSourceWal = run(dir, ["bundle", "docs", walTarget]);
    expect(inSourceWal.code).toBe(1);
    expect(inSourceWal.err).toContain("source index directory");
    expect(fs.readFileSync(walTarget)).toEqual(walBefore);

    const inSourceNew = run(dir, ["bundle", "docs", path.join(dir, "data", "docs", "new.tsb")]);
    expect(inSourceNew.code).toBe(1);
    expect(inSourceNew.err).toContain("source index directory");

    if (process.platform !== "win32") {
      const link = path.join(dir, "link.tsb");
      fs.symlinkSync(out, link);
      const viaLink = run(dir, ["bundle", "docs", link]);
      expect(viaLink.code).toBe(1);
      expect(fs.lstatSync(link).isSymbolicLink()).toBe(true);
    }
  });
});

const OLD_INDEX = path.resolve(
  import.meta.dir,
  "../../../crates/talonsearch-core/tests/formats/3/index",
);

describe("export", () => {
  const lines = (text: string): string[] => text.trim().split("\n").toSorted();

  test("an index without documents makes files that are read again", () => {
    const dir = project("export-empty", { data_dir: "data", indexes: { one: {}, two: {} } });
    fs.writeFileSync(path.join(dir, "none.jsonl"), "");
    expect(run(dir, ["import", "one", "none.jsonl"]).code).toBe(0);
    for (const file of ["a.jsonl", "a.jsonl.zst"]) {
      expect(run(dir, ["export", "one", file]).json.documents).toBe(0);
      const back = run(dir, ["import", "two", file]);
      expect([back.code, back.err], file).toEqual([0, ""]);
      expect(back.json.written).toBe(0);
    }
    const packed = fs.readFileSync(path.join(dir, "a.jsonl.zst"));
    expect(Bun.zstdDecompressSync(packed).length).toBe(0);
  });

  test("gives a served index to a new one, in a file, a packed file or a pipe", async () => {
    const config = {
      data_dir: "data",
      http: "none",
      http_unix: "s.sock",
      indexes: {
        notes: { fields: { key: "text_id", text: "text", tags: "text", n: "keep" } },
        copy: { fields: { key: "text_id", text: "text", tags: "text", n: "keep" } },
      },
    };
    const dir = project("export", config);
    const docs = Array.from({ length: 5_000 }, (_, i) => ({
      key: `é-${i}`,
      text: `line ${i}\nand "more"`,
      tags: ["a", "b"],
      n: i / 7,
    }));
    fs.writeFileSync(path.join(dir, "a.jsonl"), docs.map((d) => JSON.stringify(d)).join("\n"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    const server = spawn(BIN, ["serve"], { cwd: dir, stdio: "ignore" });
    try {
      const client = new TalonHttpClient({
        baseUrl: "http://localhost",
        unix: path.join(dir, "s.sock"),
      });
      await until("the server", () => client.health());
      await client.delete("notes", ["é-1"]);
      const piped = run(dir, ["export", "notes"]);
      expect([piped.code, piped.err]).toEqual([0, "talonsearch: 4999 documents\n"]);
      const plain = run(dir, ["export", "notes", "all.jsonl"]);
      expect(plain.json).toMatchObject({
        documents: 4_999,
        settings: { fields: { key: "text_id" } },
      });
      expect(run(dir, ["export", "data/notes", "all.jsonl.zst"]).code).toBe(0);
      const all = fs.readFileSync(path.join(dir, "all.jsonl"), "utf8");
      expect(all).toBe(piped.out);
      const packed = Bun.zstdDecompressSync(fs.readFileSync(path.join(dir, "all.jsonl.zst")));
      expect(packed.toString()).toBe(all);
      expect(JSON.parse(all.slice(0, all.indexOf("\n")))).toEqual({
        key: expect.any(String),
        n: expect.any(Number),
        text: expect.stringContaining('and "more"'),
        tags: ["a", "b"],
      });
    } finally {
      const gone = new Promise((done) => server.once("exit", done));
      server.kill();
      await gone;
    }
    expect(run(dir, ["import", "copy", "all.jsonl.zst"]).json).toMatchObject({ written: 4_999 });
    const [one, two] = ["notes", "copy"].map((name) => run(dir, ["export", name]).out);
    expect(lines(two!)).toEqual(lines(one!));

    const again = run(dir, ["export", "notes", "all.jsonl"]);
    expect([again.code, again.err]).toEqual([1, expect.stringContaining("--force")]);
    expect(run(dir, ["export", "copy", "all.jsonl", "--force"]).code).toBe(0);
    expect(fs.readdirSync(dir).filter((name) => name.endsWith(".part"))).toEqual([]);
  }, 60_000);

  test("an index of an earlier version comes out as it is, without a config", () => {
    const dir = project("export-old");
    fs.cpSync(OLD_INDEX, path.join(dir, "data/desserts"), { recursive: true });
    const { settings, ...rest } = run(dir, ["export", "data/desserts", "d.jsonl.zst"]).json;
    expect(rest).toEqual({ documents: 70, file: "d.jsonl.zst" });
    const config = { data_dir: "data", indexes: { desserts: settings } };
    fs.writeFileSync(path.join(dir, "talonsearch.json"), JSON.stringify(config));
    fs.rmSync(path.join(dir, "data/desserts"), { recursive: true });
    expect(run(dir, ["import", "desserts", "d.jsonl.zst"]).json.written).toBe(70);
    expect(run(dir, ["search", "desserts", "creme jose"]).json.total_hits).toBe(70);
  });

  test("its settings keep the order of the fields, so that phrases and equal hits stay", () => {
    const fields = { z: "title", a: "title", price: "number", brand: "filter", age: "number" };
    const make = (name: string, settings: object) =>
      project(name, { data_dir: "data", indexes: { mugs: settings } });
    const from = make("export-order", { fields });
    fs.writeFileSync(path.join(from, "in.jsonl"), '{"id":1,"z":"red","a":"mug","price":1}\n');
    expect(run(from, ["import", "mugs", "in.jsonl"]).code).toBe(0);
    const { settings } = run(from, ["export", "mugs", "out.jsonl"]).json;
    const names = Object.keys(settings.fields).filter((name) => name !== "id");
    expect(names).toEqual(Object.keys(fields));
    const to = make("export-order-again", settings);
    expect(run(to, ["import", "mugs", path.join(from, "out.jsonl")]).code).toBe(0);
    expect(run(to, ["search", "mugs", '"red mug"']).json.total_hits).toBe(1);
  });

  test("names what is damaged, writes the rest, and fails", () => {
    const dir = project("export-damaged", { data_dir: "data", indexes: { notes: {} } });
    const docs = Array.from({ length: 30_000 }, (_, i) => ({ id: i + 1, body: `text ${i * 77}` }));
    fs.writeFileSync(path.join(dir, "a.jsonl"), docs.map((d) => JSON.stringify(d)).join("\n"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    const root = path.join(dir, "data/notes");
    const files = fs.readdirSync(root).map((name) => path.join(root, name, "docstore.bin"));
    const file = files.find((f) => fs.existsSync(f) && fs.statSync(f).size > 1_000)!;
    const bytes = fs.readFileSync(file);
    bytes.fill(0xff, 500, 520);
    fs.writeFileSync(file, bytes);
    const r = run(dir, ["export", "notes", "all.jsonl"]);
    const lost = r.err.match(/^talonsearch: document \d+ cannot be read/gm)!.length;
    expect([r.code, lost]).toEqual([1, expect.any(Number)]);
    expect(lost).toBeWithin(1, 17);
    expect(r.json.documents).toBe(30_000 - lost);
    expect(lines(fs.readFileSync(path.join(dir, "all.jsonl"), "utf8"))).toHaveLength(30_000 - lost);
    expect(run(dir, ["export", "nothing"]).err).toContain("no index `nothing` in the config");
  });

  test("leaves files alone that it did not make, and of two at once one wins", async () => {
    const dir = project("export-files", { data_dir: "data", indexes: { notes: {} } });
    const docs = Array.from({ length: 20_000 }, (_, i) => ({ id: i + 1, body: `text ${i}` }));
    fs.writeFileSync(path.join(dir, "a.jsonl"), docs.map((d) => JSON.stringify(d)).join("\n"));
    expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
    fs.writeFileSync(path.join(dir, "o.jsonl.part"), "half of a download");
    expect(run(dir, ["export", "notes", "o.jsonl"]).code).toBe(0);
    expect(fs.readFileSync(path.join(dir, "o.jsonl.part"), "utf8")).toBe("half of a download");

    const all = fs.readFileSync(path.join(dir, "o.jsonl"));
    for (let round = 0; round < 5; round++) {
      const codes = await Promise.all(
        [1, 2, 3].map(
          () =>
            new Promise((done) =>
              spawn(BIN, ["export", "notes", `r${round}.jsonl`], {
                cwd: dir,
                stdio: "ignore",
              }).once("exit", done),
            ),
        ),
      );
      expect(codes.toSorted()).toEqual([0, 1, 1]);
      expect(fs.readFileSync(path.join(dir, `r${round}.jsonl`)).equals(all)).toBe(true);
    }
    const left = fs.readdirSync(dir).filter((name) => name.includes("part"));
    expect(left).toEqual(["o.jsonl.part"]);
    fs.mkdirSync(path.join(dir, "folder"));
    const folder = run(dir, ["export", "notes", "folder", "--force"]);
    expect([folder.code, folder.err]).toEqual([1, expect.stringContaining("folder is not a file")]);
  });

  test.skipIf(process.platform === "win32")(
    "only you can read an export, also in place of a file that others could read",
    async () => {
      const dir = project("export-rights", { data_dir: "data", indexes: { notes: {} } });
      const docs = Array.from({ length: 200_000 }, (_, i) => ({ id: i + 1, body: `text ${i}` }));
      fs.writeFileSync(path.join(dir, "a.jsonl"), docs.map((d) => JSON.stringify(d)).join("\n"));
      expect(run(dir, ["import", "notes", "a.jsonl"]).code).toBe(0);
      const rights = (name: string) => fs.statSync(path.join(dir, name)).mode & 0o777;
      const before = new Set(fs.readdirSync(dir));
      const writes = spawn("sh", ["-c", `umask 022; exec "$0" export notes new.jsonl`, BIN], {
        cwd: dir,
        stdio: "ignore",
      });
      const end = new Promise((done) => writes.once("exit", done));
      const seen = new Set<number>();
      while (writes.exitCode === null) {
        for (const name of fs.readdirSync(dir).filter((n) => !before.has(n))) {
          try {
            seen.add(rights(name));
          } catch {
            // It has its last name now.
          }
        }
        await Bun.sleep(0);
      }
      expect(await end).toBe(0);
      expect([...seen]).toEqual([0o600]);
      expect(rights("new.jsonl")).toBe(0o600);
      // Rights can say less than they do, as with an access list.
      fs.chmodSync(path.join(dir, "new.jsonl"), 0o644);
      expect(run(dir, ["export", "notes", "new.jsonl", "--force"]).code).toBe(0);
      expect(rights("new.jsonl")).toBe(0o600);
      // The file that a link names is replaced, and not the link.
      fs.symlinkSync("new.jsonl", path.join(dir, "link.jsonl"));
      expect(run(dir, ["export", "notes", "link.jsonl", "--force"]).code).toBe(0);
      expect(fs.readlinkSync(path.join(dir, "link.jsonl"))).toBe("new.jsonl");
    },
  );
});

test("an ID with a line break is refused, as two lines would look like two IDs", () => {
  const products = { fields: { sku: "text_id", name: "title" } };
  const dir = project("line-break", { indexes: { products } });
  for (const sku of ["part\n42", "part\r\n42", "part\r"]) {
    fs.writeFileSync(path.join(dir, "p.jsonl"), JSON.stringify({ sku, name: "Kettle" }));
    expect(run(dir, ["import", "products", "p.jsonl", "--replace"]).json.written).toBe(1);
    const refused = run(dir, ["ids", "products", "kettle"]);
    expect([refused.code, refused.out]).toEqual([1, ""]);
    expect(refused.err).toContain(`the ID ${JSON.stringify(sku)} has a line break`);
    expect(refused.err).toContain("/indexes/products/ids");
  }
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
    expect((await fetch(`http://${await addressOf(p)}/health`)).status).toBe(200);
  } finally {
    p.kill();
  }
});

test("a read-only server refuses flush, compact and persist with 403", async () => {
  const dir = project("read-only", { indexes: { a: {} } });
  fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"x"}\n');
  expect(run(dir, ["import", "a", "a.jsonl"]).code).toBe(0);
  const args = ["--data-dir", path.join(dir, "talonsearch-data"), "--http", "127.0.0.1:0"];
  const p = spawn(
    path.join(path.dirname(BIN), `talonsearchd${exe}`),
    [...args, "--read-only-live"],
    { env: { ...process.env, TALONSEARCH_HTTP_UNIX: "" }, stdio: ["ignore", "ignore", "pipe"] },
  );
  try {
    const http = await addressOf(p);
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
    const config = path.join(dir, "talonsearch.json");
    fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":2,"title":"added"}\n');
    for (const command of [
      ["search", "a", "kept"],
      ["backup", path.join(dir, "backups"), "a"],
      ["import", "a", "a.jsonl"],
    ]) {
      fs.renameSync(path.join(data, "a"), path.join(data, ".a.previous"));
      expect(() => TalonNativeIndex.fromConfig("a", { config })).toThrow(
        "talonsearch search a word",
      );
      expect(run(dir, command).err).toContain("restored `a`");
    }
    expect(run(dir, ["search", "a", "kept"]).json.total_hits).toBe(1);

    fs.mkdirSync(path.join(data, "b"));
    fs.writeFileSync(path.join(data, "b", "letters.txt"), "mine");
    expect(run(dir, ["import", "b", "a.jsonl"]).err).toContain("not part of a TalonSearch index");
    expect(fs.readFileSync(path.join(data, "b", "letters.txt"), "utf8")).toBe("mine");
    expect(run(dir, ["import", "a", "a.jsonl", "--rebuild"]).err).toContain("only works with");
  });

  test("search and ids refuse an index from before a field was private", () => {
    const config = (notes: string) => ({
      indexes: { shops: { fields: { name: "title", notes } } },
    });
    const dir = project("private_cli", config("text"));
    const docs = path.join(dir, "shops.jsonl");
    fs.writeFileSync(docs, '{"id":1,"name":"enamel mug","notes":"stolen"}\n');
    expect(run(dir, ["import", "shops", "shops.jsonl"]).code).toBe(0);
    expect(run(dir, ["ids", "shops", "stolen"]).code).toBe(0);
    fs.writeFileSync(path.join(dir, "talonsearch.json"), JSON.stringify(config("private")));
    for (const command of ["search", "ids"]) {
      const r = run(dir, [command, "shops", "stolen"]);
      expect(r.code).not.toBe(0);
      expect(r.err).toContain("was built with a different setting `fields`");
    }
  });

  test("search and ids refuse a non-strict index when config sets require_customer_filter, then recover after rebuild", () => {
    const dir = project("strict_cli", {
      indexes: { shops: { fields: { name: "title", shop: "customer" } } },
    });
    const docs = path.join(dir, "shops.jsonl");
    fs.writeFileSync(
      docs,
      '{"id":1,"name":"enamel mug","shop":7}\n{"id":2,"name":"ceramic mug","shop":8}\n',
    );
    expect(run(dir, ["import", "shops", "shops.jsonl"]).code).toBe(0);

    // Enable require_customer_filter in config without rebuilding yet: CLI reads must refuse.
    fs.writeFileSync(
      path.join(dir, "talonsearch.json"),
      JSON.stringify({
        indexes: {
          shops: { fields: { name: "title", shop: "customer" }, require_customer_filter: true },
        },
      }),
    );
    const reqFile = path.join(dir, "req.json");
    fs.writeFileSync(reqFile, '{"q":"mug","filter":{"shop":7}}');
    for (const cmd of [
      ["search", "shops", "mug"],
      ["search", "shops", "--request", reqFile],
      ["ids", "shops", "mug"],
      ["ids", "shops", "--request", reqFile],
    ]) {
      const r = run(dir, cmd);
      expect(r.code).not.toBe(0);
      expect(r.err).toContain("without `require_customer_filter`");
    }

    // Rebuild index with strict schema: unscoped CLI reads are rejected, scoped --request succeeds.
    fs.rmSync(path.join(dir, "talonsearch-data", "shops"), { recursive: true, force: true });
    expect(run(dir, ["import", "shops", "shops.jsonl"]).code).toBe(0);
    expect(run(dir, ["search", "shops", "mug"]).err).toContain("require_customer_filter");
    expect(run(dir, ["ids", "shops", "mug"]).err).toContain("require_customer_filter");
    const searched = run(dir, ["search", "shops", "--request", reqFile]);
    expect(searched.code).toBe(0);
    expect(searched.json.hits.map((h: { id: number }) => h.id)).toEqual([1]);
    const ids = run(dir, ["ids", "shops", "--request", reqFile]);
    expect(ids.code).toBe(0);
    expect(ids.out.trim()).toBe("1");

    // Swapped customer/filter field roles in config must also be rejected until rebuilt.
    const swapDir = project("strict_cli_swap", {
      indexes: {
        items: {
          fields: { name: "title", region: "customer", shop: "filter" },
          require_customer_filter: true,
        },
      },
    });
    fs.writeFileSync(
      path.join(swapDir, "items.jsonl"),
      '{"id":1,"name":"enamel mug","region":1,"shop":"7"}\n',
    );
    expect(run(swapDir, ["import", "items", "items.jsonl"]).code).toBe(0);
    fs.writeFileSync(
      path.join(swapDir, "talonsearch.json"),
      JSON.stringify({
        indexes: {
          items: {
            fields: { name: "title", shop: "customer", region: "filter" },
            require_customer_filter: true,
          },
        },
      }),
    );
    const swapReq = path.join(swapDir, "req.json");
    fs.writeFileSync(swapReq, '{"q":"mug","filter":{"shop":7}}');
    for (const cmd of [
      ["search", "items", "--request", swapReq],
      ["ids", "items", "--request", swapReq],
    ]) {
      const r = run(swapDir, cmd);
      expect(r.code).not.toBe(0);
      expect(r.err).toContain("customer field `region`, not `shop`");
    }
    fs.rmSync(path.join(swapDir, "talonsearch-data", "items"), { recursive: true, force: true });
    fs.writeFileSync(
      path.join(swapDir, "items.jsonl"),
      '{"id":1,"name":"enamel mug","shop":7,"region":"west"}\n{"id":2,"name":"ceramic mug","shop":8,"region":"west"}\n',
    );
    expect(run(swapDir, ["import", "items", "items.jsonl"]).code).toBe(0);
    expect(run(swapDir, ["search", "items", "--request", swapReq]).json.hits).toHaveLength(1);
    expect(run(swapDir, ["ids", "items", "--request", swapReq]).out.trim()).toBe("1");
  });
});

test("serve refuses a configured index whose name collides with a persisted alias", () => {
  const dir = project("alias-collision", {
    http: "127.0.0.1:0",
    indexes: { products_v2: {}, products: {} },
  });
  fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"mug"}\n');
  expect(run(dir, ["import", "products_v2", "a.jsonl"]).code).toBe(0);
  const data = path.join(dir, "talonsearch-data");
  const aliasesPath = path.join(data, "aliases.json");
  const persisted = JSON.stringify({ products: "products_v2" });
  fs.writeFileSync(aliasesPath, persisted);

  const served = run(dir, ["serve"]);
  expect(served.code).not.toBe(0);
  expect(served.err).toContain("collides with persisted alias 'products' -> 'products_v2'");
  expect(fs.existsSync(path.join(data, "products"))).toBe(false);
  expect(fs.readFileSync(aliasesPath, "utf8")).toBe(persisted);
});

test("sync --rebuild and restore refuse an index name colliding with a persisted alias", () => {
  const dir = project("alias-rebuild-restore-collision", {
    indexes: {
      products_v2: {},
      products: {
        source: { url: "postgres://127.0.0.1:1/db", table: "products" },
      },
    },
  });
  fs.writeFileSync(path.join(dir, "a.jsonl"), '{"id":1,"title":"mug"}\n');
  expect(run(dir, ["import", "products", "a.jsonl"]).code).toBe(0);
  expect(run(dir, ["backup", path.join(dir, "saved"), "products"]).code).toBe(0);
  const data = path.join(dir, "talonsearch-data");
  fs.rmSync(path.join(data, "products"), { recursive: true, force: true });
  expect(run(dir, ["import", "products_v2", "a.jsonl"]).code).toBe(0);

  const aliasesPath = path.join(data, "aliases.json");
  const persisted = JSON.stringify({ products: "products_v2" });
  fs.writeFileSync(aliasesPath, persisted);

  const rebuilt = run(dir, ["sync", "products", "--rebuild"]);
  expect(rebuilt.code).not.toBe(0);
  expect(rebuilt.err).toContain("collides with persisted alias 'products' -> 'products_v2'");
  expect(fs.existsSync(path.join(data, "products"))).toBe(false);
  expect(fs.readFileSync(aliasesPath, "utf8")).toBe(persisted);

  const restored = run(dir, ["restore", "products", path.join(dir, "saved"), "--force"]);
  expect(restored.code).not.toBe(0);
  expect(restored.err).toContain("collides with persisted alias 'products' -> 'products_v2'");
  expect(fs.existsSync(path.join(data, "products"))).toBe(false);
  expect(fs.readFileSync(aliasesPath, "utf8")).toBe(persisted);
});

test("serve reserves configured source-free index names against HTTP alias creation", async () => {
  const dir = project("alias-configured-reserve", {
    http: "127.0.0.1:0",
    indexes: { products: {} },
  });
  const startServer = async () => {
    const p = spawn(BIN, ["serve"], { cwd: dir, stdio: ["ignore", "pipe", "pipe"] });
    const addr = await addressOf(p);
    return { p, url: `http://${addr}` };
  };

  let srv = await startServer();
  try {
    const created = await fetch(`${srv.url}/indexes/products_v2`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    });
    expect(created.status).toBe(201);
    const deleted = await fetch(`${srv.url}/indexes/products`, { method: "DELETE" });
    expect(deleted.status).toBe(200);

    const conflict = await fetch(`${srv.url}/aliases/products`, {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ index: "products_v2" }),
    });
    expect(conflict.status).toBe(409);
    expect(await conflict.json()).toMatchObject({ code: "alias_conflict" });
  } finally {
    srv.p.kill("SIGKILL");
    await new Promise((r) => srv.p.once("exit", r));
  }

  // Restarting `talonsearch serve` with the same config succeeds cleanly.
  srv = await startServer();
  try {
    const health = await fetch(`${srv.url}/health`);
    expect(health.status).toBe(200);
    expect(await health.json()).toMatchObject({ ok: true });
  } finally {
    srv.p.kill("SIGKILL");
    await new Promise((r) => srv.p.once("exit", r));
  }
});

test("second serve with disjoint config fails on writer lock without mutating data_dir", async () => {
  const dir1 = project("serve-lock-first", {
    http: "127.0.0.1:0",
    indexes: { a: {} },
  });
  const sharedData = path.join(dir1, "talonsearch-data");
  const dir2 = project("serve-lock-second", {
    data_dir: sharedData,
    http: "127.0.0.1:0",
    indexes: { b: {} },
  });

  const p1 = spawn(BIN, ["serve"], { cwd: dir1, stdio: ["ignore", "pipe", "pipe"] });
  try {
    await addressOf(p1);
    const fillMarker = path.join(sharedData, ".a.fill");
    fs.writeFileSync(fillMarker, "marker\n");

    const second = run(dir2, ["serve"]);
    expect(second.code).not.toBe(0);
    expect(second.err).toContain("already open by another writable talonsearchd");
    expect(fs.existsSync(path.join(sharedData, "b"))).toBe(false);
    expect(fs.readFileSync(fillMarker, "utf8")).toBe("marker\n");
  } finally {
    p1.kill("SIGKILL");
    await new Promise((r) => p1.once("exit", r));
  }
});

test("serve with an index named aliases-coord starts cleanly without lock deadlock", async () => {
  const dir = project("aliases-coord-serve", {
    http: "127.0.0.1:0",
    indexes: { "aliases-coord": {} },
  });
  const p = spawn(BIN, ["serve"], { cwd: dir, stdio: ["ignore", "pipe", "pipe"] });
  try {
    const addr = await addressOf(p);
    const res = await fetch(`http://${addr}/indexes`);
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual(["aliases-coord"]);
  } finally {
    p.kill("SIGKILL");
    await new Promise((r) => p.once("exit", r));
  }
});
