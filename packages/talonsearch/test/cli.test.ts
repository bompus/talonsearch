// Tests the `talonsearch` command. The database tests run when TALONSEARCH_TEST_PG_BIN or
// TALONSEARCH_TEST_MARIADB_DIR names an installation; each starts its own throwaway server.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { TalonHttpClient } from "../src/http.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "../../..");
const exe = process.platform === "win32" ? ".exe" : "";
const BIN = path.join(REPO_ROOT, `target/release/talonsearch${exe}`);
const PG_BIN = process.env["TALONSEARCH_TEST_PG_BIN"];
const MARIADB_DIR = process.env["TALONSEARCH_TEST_MARIADB_DIR"];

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

function run(cwd: string, args: string[], env: Record<string, string> = {}) {
  const r = spawnSync(BIN, args, {
    cwd,
    encoding: "utf8",
    env: { ...process.env, DATABASE_URL: "", ...env },
  });
  return {
    code: r.status,
    err: r.stderr,
    json: r.stdout.startsWith("{") ? JSON.parse(r.stdout) : undefined,
  };
}

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const s = net.createServer().listen(0, "127.0.0.1", () => {
      const { port } = s.address() as net.AddressInfo;
      s.close(() => resolve(port));
    });
  });
}

async function until<T>(label: string, fn: () => Promise<T | undefined | false>): Promise<T> {
  const deadline = Date.now() + 20_000;
  for (;;) {
    const v = await fn().catch(() => undefined);
    if (v !== undefined && v !== false) {
      return v;
    }
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${label}`);
    }
    await Bun.sleep(25);
  }
}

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

interface Sql {
  url: string;
  exec(sql: string): void;
}

/** Runs the same source scenario against either database. */
function databaseSuite(label: string, start: (dir: string) => Promise<Sql>, stop: () => void) {
  describe(label, () => {
    let db: Sql;
    let serve: ChildProcess | null = null;
    const pg = label === "PostgreSQL";
    const uuid = (n: number) => `0198c7a2-7e5b-7c31-9f64-0000000000${String(n).padStart(2, "0")}`;

    beforeAll(async () => {
      db = await start(path.join(tmpDir, `db-${label}`));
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
    });
    afterAll(() => {
      serve?.kill("SIGKILL");
      stop();
    });

    test("drafts, checks, syncs and follows", async () => {
      const dir = project(`src-${label}`);
      const env = { DATABASE_URL: db.url };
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
      expect(fs.readFileSync(file, "utf8")).not.toContain(db.url);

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
      await startServe();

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

      // Changes made while the server is down are applied when it returns.
      serve?.kill("SIGTERM");
      await until("serve to stop", async () => serve?.exitCode !== null || serve.signalCode);
      db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(5)}', 'Offline Ladle')`);
      db.exec(`DELETE FROM products WHERE id = '${uuid(4)}'`);
      // The marker says an earlier fill was cut short, so this start must fill again.
      fs.writeFileSync(path.join(dir, "talonsearch-data", ".products.filling"), "");
      await startServe();
      await until("offline insert", async () => (await products.getDoc(uuid(5))) !== null);
      await until("offline delete", async () => (await products.getDoc(uuid(4))) === null);
      expect(log).toContain("`products` filled from");
      expect(fs.existsSync(path.join(dir, "talonsearch-data", ".products.filling"))).toBe(false);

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

        // The same while serving: reconnecting to a new slot would skip changes, so serve stops,
        // and the next start reads the tables again.
        await until("slot drop under a live stream", async () => {
          db.exec("SELECT pg_terminate_backend(active_pid) FROM pg_replication_slots");
          db.exec("SELECT pg_drop_replication_slot('talonsearch')");
          return true;
        });
        db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(7)}', 'Lost Lantern')`);
        db.exec("SELECT pg_create_logical_replication_slot('talonsearch', 'pgoutput')");
        await until("serve to give up", async () => serve?.exitCode !== null);
        expect(log).toContain("changes were missed");
        await startServe();
        expect((await products.getDoc(uuid(7)))?.["name"]).toBe("Lost Lantern");
      }

      config.indexes.again = config.indexes.products;
      fs.writeFileSync(file, JSON.stringify(config));
      serve?.kill("SIGTERM");
      await until("final stop", async () => serve?.exitCode !== null || serve.signalCode);
      expect(run(dir, ["serve"], env).err).toContain("give one of them its own `slot`");

      // Sharing a connection must not lend one login's access to another index.
      delete config.indexes.again;
      config.indexes.makers.source.url = db.url.replace("//app", "//intern");
      fs.writeFileSync(file, JSON.stringify(config));
      expect(run(dir, ["serve"], env).err).toContain("need the same `url`");
    }, 60_000);
  });
}

if (PG_BIN) {
  let dir = "";
  databaseSuite(
    "PostgreSQL",
    async (d) => {
      dir = d;
      const port = await freePort();
      const bin = (name: string, args: string[]) => {
        const r = spawnSync(path.join(PG_BIN, name), args, { encoding: "utf8", stdio: "pipe" });
        if (r.status !== 0) {
          throw new Error(`${name}: ${r.stderr}`);
        }
        return r.stdout;
      };
      bin("initdb", ["-D", dir, "-U", "app", "--auth=trust", "--encoding=UTF8", "--no-sync"]);
      fs.appendFileSync(
        path.join(dir, "postgresql.conf"),
        `listen_addresses='127.0.0.1'\nport=${port}\nunix_socket_directories=''\nwal_level=logical\nfsync=off\n`,
      );
      spawnSync(path.join(PG_BIN, "pg_ctl"), ["-D", dir, "-l", `${dir}.log`, "-w", "start"], {
        stdio: "ignore",
      });
      bin("createdb", ["-h", "127.0.0.1", "-p", String(port), "-U", "app", "shop"]);
      const url = `postgres://app@127.0.0.1:${port}/shop`;
      return { url, exec: (sql) => void bin("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]) };
    },
    () => spawnSync(path.join(PG_BIN, "pg_ctl"), ["-D", dir, "-m", "immediate", "stop"]),
  );
}

describe.skipIf(!PG_BIN)("talonsearch-pg-cdc", () => {
  test("waits for a starting server, and stops when its slot is replaced", async () => {
    const dir = path.join(tmpDir, "db-follower");
    const port = await freePort();
    const pgRun = (name: string, args: string[]) => {
      const r = spawnSync(path.join(PG_BIN ?? "", name), args, {
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
      });
      if (r.status !== 0) {
        throw new Error(`${name}: ${r.stderr}`);
      }
    };
    pgRun("initdb", ["-D", dir, "-U", "app", "--auth=trust", "--encoding=UTF8", "--no-sync"]);
    fs.appendFileSync(
      path.join(dir, "postgresql.conf"),
      `listen_addresses='127.0.0.1'\nport=${port}\nunix_socket_directories=''\nwal_level=logical\nfsync=off\n`,
    );
    const pgCtl = (...args: string[]) =>
      spawnSync(path.join(PG_BIN ?? "", "pg_ctl"), ["-D", dir, "-l", `${dir}.log`, "-w", ...args], {
        stdio: "ignore",
      });
    const url = `postgres://app@127.0.0.1:${port}/postgres`;
    const exec = (sql: string) => pgRun("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]);
    const mapping = path.join(tmpDir, "follower.json");
    fs.writeFileSync(
      mapping,
      JSON.stringify({ schema: "public", table: "t", id_col: "id", title_col: "title" }),
    );
    let follower: ChildProcess | null = null;
    try {
      pgCtl("start");
      exec("CREATE TABLE t (id int PRIMARY KEY, title text)");
      exec("INSERT INTO t VALUES (1, 'First')");
      exec("CREATE PUBLICATION p FOR TABLE t");
      pgCtl("-m", "fast", "stop");

      let log = "";
      follower = spawn(path.join(path.dirname(BIN), "talonsearch-pg-cdc"), [
        ...["--url", url, "--slot", "s", "--publication", "p", "--mapping", mapping],
        ...["--index-dir", path.join(tmpDir, "follower-index")],
        ...["--create-slot", "--backfill", "--print-ready"],
      ]);
      follower.stdout?.on("data", (c) => (log += String(c)));
      follower.stderr?.on("data", (c) => (log += String(c)));
      await until("a refused connection", async () => log.includes("reconnecting"));
      pgCtl("start");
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
      pgCtl("-m", "immediate", "stop");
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
