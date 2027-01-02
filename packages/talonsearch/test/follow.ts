// What `serve` does with a database, for a test file of each.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { TalonHttpClient } from "../src/http.ts";
import { TalonNativeIndex } from "../src/native-bun.ts";
import { BIN, freePort, project, run, tmpDir, until } from "./cli.ts";
import { documents, openLink, start as startProgram, type Link } from "./link.ts";

export interface Sql {
  url: string;
  exec(sql: string): void;
}

/** Runs the same source scenario against either database. */
export function databaseSuite(
  label: string,
  start: (dir: string) => Promise<Sql>,
  stop: () => void,
) {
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

    /** Several values in one column. MariaDB has JSON as text. */
    const list = (...values: string[]) => {
      const json = JSON.stringify(values);
      return pg ? `{${json.slice(1, -1)}}` : json;
    };

    beforeAll(async () => {
      db = await start(path.join(tmpDir, `db-${label}`));
      front = await freePort();
      await connect();
      const json = pg ? "jsonb" : "longtext";
      db.exec(`CREATE TABLE products (
        id ${pg ? "uuid" : "varchar(36)"} PRIMARY KEY, name text NOT NULL, summary text, description text,
        account_id int, state varchar(20), price ${pg ? "numeric" : "decimal(10,2)"}, attrs ${json},
        in_stock ${pg ? "boolean" : "tinyint(1)"}, created_at timestamp NULL, deleted_at timestamp NULL,
        password_hash text, tags ${pg ? "text[]" : json})`);
      db.exec(`CREATE TABLE makers (id int PRIMARY KEY, title varchar(100))`);
      db.exec(`CREATE TABLE notes (id int PRIMARY KEY, title varchar(100), maker_id int)`);
      db.exec(
        `CREATE TABLE notes_big (id char(4) PRIMARY KEY, title varchar(100), intro text, body ${pg ? "text" : "mediumtext"}, deleted_at timestamp NULL)`,
      );
      db.exec(`INSERT INTO products VALUES
        ('${uuid(1)}', 'Enamel Mug', 'Camping', 'Holds 350 ml', 7, 'active', 12.5, '{"colour":"red"}', ${pg ? "true" : "1"}, '2026-03-01 09:00:00', NULL, 'secret', '${list("camping", "dark red")}'),
        ('${uuid(2)}', 'Old Mug', NULL, NULL, 7, 'active', 1, NULL, NULL, NULL, '2026-01-01 00:00:00', 'secret', NULL),
        ('${uuid(3)}', 'Tin Plate', NULL, 'Flat', 8, 'draft', NULL, NULL, ${pg ? "false" : "0"}, NULL, NULL, 'secret', NULL)`);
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
      expect(config.indexes.products.fields).toEqual({
        id: "text_id",
        name: "title",
        summary: "text",
        description: "text",
        account_id: "customer",
        state: "filter",
        created_at: "date",
      });
      expect(config.indexes.products.source).toEqual({
        url: "$DATABASE_URL",
        table: "products",
        soft_delete: "deleted_at",
      });
      expect(fs.readFileSync(file, "utf8")).not.toContain(env.DATABASE_URL);

      const port = await freePort();
      config.http = `127.0.0.1:${port}`;
      const more = { price: "number", attrs: "keep", tags: "filter", in_stock: "filter" };
      Object.assign(config.indexes.products.fields, more);
      delete config.indexes.notes;
      config.indexes.notes_big.fields.intro = "text";
      config.indexes.notes_by_maker = {
        fields: { title: "title", maker: "text" },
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
        in_stock: true,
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
      config.indexes.makers.language = "none";
      fs.writeFileSync(file, JSON.stringify(config));
      expect(run(dir, ["sync", "makers"], env).err).toContain("--rebuild");
      expect(run(dir, ["sync", "makers", "--rebuild"], env).json.indexes[0].written).toBe(1);
      expect(run(dir, ["search", "makers", "pottery"]).json.total_hits).toBe(1);

      // So does an index that cannot be read.
      const old = path.join(dir, "talonsearch-data", "makers");
      const segment = fs.readdirSync(old).find((name) => name.startsWith("seg_"))!;
      const meta = fs.openSync(path.join(old, segment, "meta.json"), "r+");
      fs.writeSync(meta, "old!", 0);
      fs.closeSync(meta);
      expect(run(dir, ["search", "makers", "pottery"]).err).toContain("build it again");
      expect(run(dir, ["sync", "makers", "--rebuild"], env).err).toContain("cannot be read");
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
      const own = { price: { max: 20 }, tags: "dark red", in_stock: true };
      expect((await products.search("mug", { filter: own })).total_hits).toBe(1);
      db.exec(`UPDATE products SET tags = '${list("tin")}', price = 30 WHERE id = '${uuid(1)}'`);
      await until("the new tag", async () => {
        const filter = { tags: "tin", price: 30 };
        return (await products.search("mug", { filter })).total_hits === 1;
      });
      expect((await products.search("mug", { filter: own })).total_hits).toBe(0);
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
        /^[0-9a-f]{16} [0-9a-f]{16}( [0-9]+)?$/,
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
          db.exec("SELECT pg_drop_replication_slot('talonsearch_shop')");
          return true;
        });
        db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(6)}', 'Gap Goblet')`);
        db.exec("SELECT pg_create_logical_replication_slot('talonsearch_shop', 'pgoutput')");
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
          db.exec("SELECT pg_drop_replication_slot('talonsearch_shop')");
          return true;
        });
        db.exec(`INSERT INTO products (id, name) VALUES ('${uuid(7)}', 'Lost Lantern')`);
        db.exec("SELECT pg_create_logical_replication_slot('talonsearch_shop', 'pgoutput')");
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
      // The changes of the last moment before the stop are sent again, and end as they did.
      await until("no row", async () => (await client.search("makers", "")).total_hits === 0);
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

    test("follows without a server, and is ready when every index is filled", async () => {
      db.exec("CREATE TABLE quiet (id int PRIMARY KEY, title varchar(50))");
      db.exec("INSERT INTO quiet VALUES (1, 'One'), (2, 'Two')");
      db.exec("CREATE VIEW quiet_view AS SELECT id, title FROM quiet");
      // Nothing listens at the address yet.
      const front = await freePort();
      const target = Number(new URL(db.url).port);
      const url = db.url.replace(`:${target}/`, `:${front}/`);
      const names = pg ? { slot: "quiet", publication: "quiet" } : {};
      // `follow` needs a server that tells when others see a change, as MySQL does only with GTIDs.
      const tellsVisibility = label !== "MySQL";
      const dir = project(`quiet-${label}`, {
        http: "none",
        indexes: {
          followed: { source: { url: "$DATABASE_URL", table: "quiet", ...names } },
          timed: { source: { url: "$DATABASE_URL", query: "SELECT * FROM quiet", every: "1h" } },
          // Only the database can tell that this one is read on a timer.
          viewed: { source: { url: "$DATABASE_URL", table: "quiet_view", ...names } },
          ...(tellsVisibility && {
            joined: {
              source: {
                ...{ url: "$DATABASE_URL", table: "quiet_view", ...names },
                follow: { quiet: "id" },
              },
            },
          }),
          own: {},
          later: {},
        },
      });
      // Another program writes to one index without a source, and has not made the other one yet.
      const data = path.join(dir, "talonsearch-data");
      const writer = TalonNativeIndex.openOrCreate(path.join(data, "own"));
      const p = startProgram("talonsearch", ["serve"], dir, url);
      const isReady = (): boolean => /^READY$/m.test(p.log());
      const count = (index: string): number =>
        Object.keys(documents(path.join(dir, "talonsearch-data", index))).length;
      let opened: Link | undefined;
      try {
        await p.says("again in 2s");
        expect([p.process.exitCode, isReady()]).toEqual([null, false]);
        writer.upsert([{ id: 7, title: "Mine" }]);
        opened = await openLink(front, () => target);
        await until(p.log, async () => isReady(), 45);
        const filled = ["followed", "timed", "viewed", ...(tellsVisibility ? ["joined"] : [])];
        expect(filled.map(count)).toEqual(filled.map(() => 2));
        expect(count("own")).toBe(1);
        expect(p.log()).toContain("`viewed` is read from table quiet_view every 60s");
        if (process.platform === "linux") {
          // Those that filled the indexes have ended, with the memory of each.
          const threads = () => fs.readdirSync(`/proc/${p.process.pid}/task`).length;
          await until(
            () => `${threads()} threads`,
            async () => threads() <= 10,
          );
        }
        db.exec("INSERT INTO quiet VALUES (3, 'Three')");
        await until(p.log, async () => count("followed") === 3);
        if (tellsVisibility) {
          await until(p.log, async () => count("joined") === 3);
        }
        expect(p.log()).not.toContain("listening on");
        expect(fs.readdirSync(data).filter((f) => /own|later/.test(f))).toEqual(["own"]);

        const idle = project(`idle-${label}`, { http: "none", indexes: { own: {} } });
        expect(run(idle, ["serve"]).err).toContain("nothing to do");
        expect(fs.readdirSync(idle)).toEqual(["talonsearch.json"]);
      } finally {
        writer.close();
        await p.stop();
        opened?.close();
      }
    }, 90_000);

    test("without a server, ends at a timed source that waiting cannot help", async () => {
      db.exec("CREATE TABLE timed (id int PRIMARY KEY, title varchar(50))");
      db.exec("CREATE VIEW timed_view AS SELECT id, title FROM timed");
      const timed = (name: string, table: string): string =>
        project(`timed-${name}-${label}`, {
          http: "none",
          indexes: { timed: { source: { url: "$DATABASE_URL", table, every: "1s" } } },
        });
      const view = project(`timed-view-${label}`, {
        http: "none",
        indexes: { timed: { source: { url: "$DATABASE_URL", table: "timed_view" } } },
      });
      const stranger = new URL(db.url);
      stranger.username = "stranger";
      stranger.password = "wrong";
      for (const [dir, url, why] of [
        [timed("login", "timed"), stranger.href, "stranger"],
        [timed("missing", "nowhere"), db.url, "nowhere"],
        [view, stranger.href, "stranger"],
      ] as const) {
        const p = startProgram("talonsearch", ["serve"], dir, url);
        try {
          await until(p.log, async () => p.process.exitCode !== null);
          expect(p.process.exitCode).toBe(1);
          expect(p.log()).toContain(why);
          expect(p.log()).not.toContain("READY");
        } finally {
          await p.stop();
        }
      }

      // Once it was ready, the last good copy stays.
      const p = startProgram("talonsearch", ["serve"], timed("later", "timed"), db.url);
      try {
        await p.says("READY");
        db.exec("ALTER TABLE timed RENAME TO timed_away");
        await p.says("could not sync");
        db.exec("ALTER TABLE timed_away RENAME TO timed");
        db.exec("INSERT INTO timed VALUES (1, 'One')");
        await p.says("1 written");
      } finally {
        await p.stop();
      }
    }, 60_000);

    test("refuses a query that returns an ID twice", () => {
      const env = { DATABASE_URL: db.url };
      db.exec("CREATE TABLE posts (id varchar(9) PRIMARY KEY, title varchar(50))");
      db.exec("CREATE TABLE tags (post varchar(9), tag varchar(50))");
      db.exec("INSERT INTO posts VALUES ('p1', 'One'), ('p2', 'Two')");
      db.exec("INSERT INTO tags VALUES ('p1', 'red'), ('p2', 'green'), ('p2', 'blue')");
      const together = pg ? "string_agg(tag, ' ')" : "GROUP_CONCAT(tag SEPARATOR ' ')";
      const joined = (columns: string, group = ""): string =>
        project(`twice-${label}`, {
          indexes: {
            posts: {
              fields: { id: "text_id", title: "title", tags: "text" },
              source: {
                url: "$DATABASE_URL",
                query: `SELECT p.id, p.title, ${columns} AS tags FROM posts p JOIN tags t ON t.post = p.id ${group}`,
              },
            },
          },
        });
      const good = joined(together, "GROUP BY p.id, p.title");
      expect(run(good, ["check"], env).json.ok).toBe(true);
      expect(run(good, ["sync"], env).json.indexes[0].written).toBe(2);
      const bad = joined("tag");
      const why = "returns a text ID more than once";
      expect(run(bad, ["check"], env).json.indexes[0].error).toContain(why);
      expect(run(bad, ["sync"], env).err).toContain(why);
      // What was there stays.
      expect(run(bad, ["search", "posts", "green"]).json.total_hits).toBe(1);
      expect(run(bad, ["sync", "--rebuild"], env).err).toContain(why);
      expect(run(bad, ["search", "posts", "blue"]).json.total_hits).toBe(1);

      // The same as a view.
      db.exec(
        "CREATE VIEW tagged AS SELECT p.id, p.title, t.tag AS tags FROM posts p JOIN tags t ON t.post = p.id",
      );
      const view = project(`twice-view-${label}`, {
        indexes: {
          posts: {
            fields: { id: "text_id", title: "title", tags: "text" },
            source: { url: "$DATABASE_URL", table: "tagged", every: "1h" },
          },
        },
      });
      expect(run(view, ["check"], env).json.indexes[0].error).toContain(`table tagged ${why}`);
      expect(run(view, ["sync"], env).err).toContain(why);
      db.exec("DELETE FROM tags WHERE tag = 'blue'");
      expect(run(view, ["check"], env).json.ok).toBe(true);
      expect(run(view, ["sync"], env).json.indexes[0].written).toBe(2);
    }, 30_000);

    test.skipIf(pg)(
      "gets all of a GROUP_CONCAT",
      () => {
        db.exec("CREATE TABLE parts (id int, n int, part text)");
        // 2 MB, past the limit of MariaDB too.
        const part = "REPEAT('word ', 13000)";
        db.exec(
          `INSERT INTO parts VALUES ${Array.from({ length: 32 }, (_, i) => `(1, ${i}, CONCAT('part${i} ', ${part}))`).join(", ")}`,
        );
        const dir = project(`parts-${label}`, {
          indexes: {
            parts: {
              source: {
                url: "$DATABASE_URL",
                query:
                  "SELECT id, 'All' AS title, GROUP_CONCAT(part ORDER BY n SEPARATOR ' ') AS body FROM parts GROUP BY id",
              },
            },
          },
        });
        expect(run(dir, ["sync"], { DATABASE_URL: db.url }).json.indexes[0].written).toBe(1);
        // Without the document, which is too long to print.
        const request = JSON.stringify({ q: "part0 AND part31" });
        const found = run(dir, ["search", "parts", "--request", "-"], {}, request);
        expect(found.json.total_hits).toBe(1);
      },
      30_000,
    );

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

    test("leaves out a row that cannot be indexed, and says so", async () => {
      db.exec("CREATE TABLE deals (id int PRIMARY KEY, title varchar(100), sold varchar(40))");
      db.exec("INSERT INTO deals VALUES (1, 'Lamp', '2026-01-02'), (2, 'Lamp', 'soon')");
      const source = { url: "$DATABASE_URL" };
      const fields = { title: "title", sold: "date" };
      const dir = project(`deals-${label}`, {
        ...{ http: "none", http_unix: "s.sock" },
        indexes: {
          live: { fields, source: { ...source, table: "deals" } },
          timed: { fields, source: { ...source, query: "SELECT * FROM deals", every: "1s" } },
        },
      });
      expect(run(dir, ["sync", "live"], { DATABASE_URL: db.url }).json.indexes).toEqual([
        { index: "live", written: 1, unchanged: 0, deleted: 0, skipped_rows: 1 },
      ]);
      const client = new TalonHttpClient({ unix: path.join(dir, "s.sock") });
      let p = startProgram("talonsearch", ["serve"], dir, db.url);
      const shows = async (ids: number[], skipped?: number): Promise<void> => {
        const want = JSON.stringify([ids, ids, skipped && { live: skipped, timed: skipped }]);
        let got = "";
        await until(
          () => `${got} is not ${want}: ${p.log()}`,
          async () => {
            const of = async (name: string) =>
              (await client.search(name, "lamp")).hits.map((h) => h.id).toSorted();
            const { skipped_rows } = await client.health();
            got = JSON.stringify([await of("live"), await of("timed"), skipped_rows]);
            return got === want;
          },
        );
      };
      try {
        await p.says("READY");
        await shows([1], 1);
        db.exec("UPDATE deals SET sold = '2026-01-03' WHERE id = 2");
        db.exec("INSERT INTO deals VALUES (3, 'Lamp', '2026-01-04')");
        await until(p.log, async () => (await client.search("live", "lamp")).total_hits === 3);
        // Its document goes, as it shows what the row had before.
        db.exec("UPDATE deals SET sold = 'never' WHERE id = 1");
        await until(p.log, async () => (await client.search("live", "lamp")).total_hits === 2);
        expect(p.log()).toContain("row 1: column `sold` must be a date");
        await p.stop();
        p = startProgram("talonsearch", ["serve"], dir, db.url);
        await p.says("READY");
        db.exec("INSERT INTO deals VALUES (4, 'Lamp', '2026-01-05')");
        await until(p.log, async () => (await client.search("live", "lamp")).total_hits === 3);
        db.exec("DELETE FROM deals WHERE id = 1");
        db.exec("INSERT INTO deals VALUES (5, 'Lamp', '2026-01-05')");
        await until(p.log, async () => (await client.search("live", "lamp")).total_hits === 4);
      } finally {
        await p.stop();
      }
    }, 60_000);
  });
}
