// A database writes a commit to its log before others can see it. While it waits for a standby, that can
// last. What is read in between is older than the log says.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, tmpDir, until } from "./cli.ts";
import { documents, start } from "./link.ts";
import { MARIADB_DIR, MYSQL_DIR, startMariaDb, startMySql, type MariaDb } from "./mariadb.ts";

/** `serve` for one table. */
const served = (name: string, table: string, more: object = {}): string =>
  project(`late-${name}`, {
    ...{ http: "none", http_unix: "s.sock" },
    indexes: { [table]: { ...more, source: { url: "$DATABASE_URL", table } } },
  });
const titles = (dir: string, table: string): unknown[] =>
  Object.values(documents(path.join(dir, "talonsearch-data", table)))
    .map((d) => d["title"])
    .toSorted();

for (const [label, home, open] of [
  ["MariaDB", MARIADB_DIR, startMariaDb],
  ["MySQL", MYSQL_DIR, (dir: string, port: number) => startMySql(dir, port)],
  ["MySQL with GTIDs", MYSQL_DIR, (dir: string, port: number) => startMySql(dir, port, true)],
] as const) {
  describe.skipIf(!home)(`${label}, a commit that is not visible yet`, () => {
    let db: MariaDb;
    const side = label === "MariaDB" ? ["master", "slave"] : ["source", "replica"];
    const set = (name: string, value: string): void =>
      db.exec(`SET GLOBAL rpl_semi_sync_${side[0]}_${name} = ${value}`);
    beforeAll(async () => {
      db = await open(path.join(tmpDir, `late-${label.replaceAll(" ", "-")}`), await freePort());
      if (label !== "MariaDB") {
        db.exec("INSTALL PLUGIN rpl_semi_sync_source SONAME 'semisync_source.so'");
      }
      set("wait_point", "'AFTER_SYNC'");
      set("timeout", "60000");
      set(`wait_no_${side[1]}`, "1");
    }, 120_000);
    afterAll(() => db.process.kill("SIGKILL"));

    /** Runs a change that is in the binlog at once and becomes visible with `release`. */
    const hold = async (sql: string): Promise<() => Promise<unknown>> => {
      set("enabled", "1");
      const using = new Bun.SQL(db.url.replace(/\?.*/, ""), {
        max: 1,
        ...{ allowPublicKeyRetrieval: true },
      });
      const done = using.unsafe(sql).then(() => using.close());
      await Bun.sleep(500);
      return () => {
        set("enabled", "0");
        return done;
      };
    };

    test("is not lost by a first fill", async () => {
      db.exec("CREATE TABLE fresh (id int PRIMARY KEY, title varchar(50))");
      db.exec("INSERT INTO fresh VALUES (1, 'Old')");
      const dir = served(`fresh-${label}`, "fresh");
      const release = await hold("UPDATE fresh SET title = 'New'");
      const p = start("talonsearch", ["serve"], dir, db.url);
      try {
        // Long enough to read the table, if it does not wait.
        await Bun.sleep(1500);
        await release();
        await p.says("following changes");
        db.exec("INSERT INTO fresh VALUES (2, 'Then')");
        await until(p.log, async () => titles(dir, "fresh").includes("Then"));
        expect(titles(dir, "fresh")).toEqual(["New", "Then"]);
      } finally {
        await p.stop();
      }
    }, 60_000);

    test("is not lost when a table is read again", async () => {
      db.exec("CREATE TABLE again (id int PRIMARY KEY, title varchar(50))");
      db.exec("INSERT INTO again VALUES (1, 'Old')");
      const dir = served(`again-${label}`, "again");
      let p = start("talonsearch", ["serve"], dir, db.url);
      try {
        await p.says("following changes");
        const release = await hold("INSERT INTO again VALUES (2, 'New')");
        // The binlog has it, so the index does too.
        await until(p.log, async () => titles(dir, "again").includes("New"));
        await p.stop();
        fs.rmSync(path.join(dir, "talonsearch-data/.again.fill"));
        p = start("talonsearch", ["serve"], dir, db.url);
        await Bun.sleep(1500);
        await release();
        await p.says("following changes");
        db.exec("INSERT INTO again VALUES (3, 'Then')");
        await until(p.log, async () => titles(dir, "again").includes("Then"));
        expect(titles(dir, "again")).toEqual(["New", "Old", "Then"]);
      } finally {
        set("enabled", "0");
        await p.stop();
      }
    }, 60_000);

    test("is not lost by the first copy of the program on its own", async () => {
      db.exec("CREATE TABLE alone (id int PRIMARY KEY, title varchar(50))");
      db.exec("INSERT INTO alone VALUES (1, 'Old')");
      const dir = project(`late-alone-${label}`);
      const mapping = { schema: "shop", table: "alone", id_col: "id", title_col: "title" };
      fs.writeFileSync(path.join(dir, "mapping.json"), JSON.stringify(mapping));
      const release = await hold("UPDATE alone SET title = 'New'");
      const p = start(
        "talonsearch-mysql-cdc",
        [
          ...["--url", db.url, "--mapping", "mapping.json", "--index-dir", "data"],
          ...["--print-ready", "--backfill"],
        ],
        dir,
      );
      const now = () => Object.values(documents(path.join(dir, "data"))).map((d) => d["title"]);
      try {
        await Bun.sleep(1500);
        await release();
        await p.says("READY");
        db.exec("INSERT INTO alone VALUES (2, 'Then')");
        await until(p.log, async () => now().includes("Then"));
        expect(now().toSorted()).toEqual(["New", "Then"]);
      } finally {
        await p.stop();
      }
    }, 60_000);
  });
}
