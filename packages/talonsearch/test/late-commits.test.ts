// A database writes a commit to its log before others can see it. While it waits for a standby, that can
// last. What is read in between is older than the log says.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, tmpDir, until } from "./cli.ts";
import { documents, start } from "./link.ts";
import { MARIADB_DIR, MYSQL_DIR, startMariaDb, startMySql, type MariaDb } from "./mariadb.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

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

describe.skipIf(!PG_BIN)("PostgreSQL, a commit that is not visible yet", () => {
  let dir = "";
  let url = "";
  const exec = (sql: string) => pgRun("psql", [url, "-qAtv", "ON_ERROR_STOP=1", "-c", sql]);
  beforeAll(async () => {
    dir = path.join(tmpDir, "late-pg");
    const port = await freePort();
    pgInit(dir, port);
    pgCtl(dir, "start");
    url = `postgres://app@127.0.0.1:${port}/postgres`;
  }, 60_000);
  afterAll(() => pgCtl(dir, "-m", "immediate", "stop"));

  /** Whether commits wait for a standby, which there is none of. */
  const wait = async (on: boolean): Promise<void> => {
    exec(`ALTER SYSTEM SET synchronous_standby_names = '${on ? "none" : ""}'`);
    exec("SELECT pg_reload_conf()");
    await Bun.sleep(300);
  };
  const hold = async (sql: string): Promise<() => Promise<unknown>> => {
    await wait(true);
    const using = new Bun.SQL(url, { max: 1 });
    const done = using.unsafe(sql).then(() => using.close());
    await Bun.sleep(500);
    return async () => {
      await wait(false);
      await done;
    };
  };
  const slot = (name: string, table: string, more: object = {}): string =>
    project(`late-${name}`, {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: {
        [table]: {
          ...more,
          source: { url: "$DATABASE_URL", table, slot: name, publication: name },
        },
      },
    });

  test("is not lost when one row is read for a value that was left out", async () => {
    exec("CREATE TABLE big (id int PRIMARY KEY, title text, intro text, body text)");
    exec("ALTER TABLE big ALTER body SET STORAGE EXTERNAL");
    exec("INSERT INTO big VALUES (1, 'Row', 'before', repeat('long ', 2000))");
    // Joined, so that one part alone cannot be put in.
    const at = slot("late_row", "big", { fields: { title: "title", body: ["intro", "body"] } });
    const p = start("talonsearch", ["serve"], at, url);
    const body = () =>
      String(documents(path.join(at, "talonsearch-data/big"))["1"]?.["body"]).slice(0, 5);
    try {
      await p.says("following changes");
      const release = await hold("UPDATE big SET intro = 'after'");
      await Bun.sleep(1000);
      await release();
      exec("INSERT INTO big VALUES (2, 'Then', '', '')");
      await until(p.log, async () => titles(at, "big").includes("Then"));
      expect(body()).toBe("after");
    } finally {
      await wait(false);
      await p.stop();
    }
  }, 60_000);

  test("is not taken for a change of a former table", async () => {
    exec("CREATE TABLE swap (id int PRIMARY KEY, title text)");
    exec("INSERT INTO swap VALUES (1, 'Former')");
    const at = slot("late_swap", "swap");
    const p = start("talonsearch", ["serve"], at, url);
    try {
      await p.says("following changes");
      const release = await hold(`BEGIN; ALTER TABLE swap RENAME TO swap_old;
        CREATE TABLE swap (id int PRIMARY KEY, title text);
        ALTER PUBLICATION late_swap ADD TABLE swap; INSERT INTO swap VALUES (2, 'New'); COMMIT`);
      await Bun.sleep(1000);
      await release();
      await until(
        () => `New, not ${titles(at, "swap").join()}: ${p.log()}`,
        async () => titles(at, "swap").join() === "New",
      );
    } finally {
      await wait(false);
      await p.stop();
    }
  }, 60_000);

  test("is not lost when a table is read again", async () => {
    exec("CREATE TABLE again (id int PRIMARY KEY, title text)");
    exec("INSERT INTO again VALUES (1, 'Old')");
    const at = slot("late_again", "again");
    let p = start("talonsearch", ["serve"], at, url);
    try {
      await p.says("following changes");
      const release = await hold("INSERT INTO again VALUES (2, 'New')");
      await until(p.log, async () => titles(at, "again").includes("New"));
      await p.stop();
      fs.rmSync(path.join(at, "talonsearch-data/.again.fill"));
      p = start("talonsearch", ["serve"], at, url);
      await Bun.sleep(1500);
      await release();
      await p.says("following changes");
      exec("INSERT INTO again VALUES (3, 'Then')");
      await until(p.log, async () => titles(at, "again").includes("Then"));
      expect(titles(at, "again")).toEqual(["New", "Old", "Then"]);
    } finally {
      await wait(false);
      await p.stop();
    }
  }, 60_000);

  test("is not lost by a first fill", async () => {
    exec("CREATE TABLE fresh (id int PRIMARY KEY, title text)");
    exec("INSERT INTO fresh VALUES (1, 'Old')");
    const at = slot("late_fresh", "fresh");
    const release = await hold("UPDATE fresh SET title = 'New'");
    // Its own publication would wait for the standby too.
    const p = start("talonsearch", ["serve"], at, url);
    try {
      await Bun.sleep(1500);
      await release();
      await p.says("following changes");
      exec("INSERT INTO fresh VALUES (2, 'Then')");
      await until(p.log, async () => titles(at, "fresh").includes("Then"));
      expect(titles(at, "fresh")).toEqual(["New", "Then"]);
    } finally {
      await wait(false);
      await p.stop();
    }
  }, 60_000);

  test("is not lost by the first copy of the program on its own from a slot that is there", async () => {
    exec("CREATE TABLE alone (id int PRIMARY KEY, title text)");
    exec("INSERT INTO alone VALUES (1, 'Old')");
    exec("CREATE PUBLICATION late_alone FOR TABLE alone");
    exec("SELECT pg_create_logical_replication_slot('late_alone', 'pgoutput')");
    const at = project("late-alone-pg");
    const mapping = { schema: "public", table: "alone", id_col: "id", title_col: "title" };
    fs.writeFileSync(path.join(at, "mapping.json"), JSON.stringify(mapping));
    const release = await hold("UPDATE alone SET title = 'New'");
    // Someone has read the slot past the change.
    exec("SELECT pg_replication_slot_advance('late_alone', pg_current_wal_insert_lsn())");
    const p = start(
      "talonsearch-pg-cdc",
      [
        ...["--url", url, "--slot", "late_alone", "--publication", "late_alone", "--backfill"],
        ...["--mapping", "mapping.json", "--index-dir", "data", "--print-ready"],
      ],
      at,
    );
    const now = () => Object.values(documents(path.join(at, "data"))).map((d) => d["title"]);
    try {
      await Bun.sleep(1500);
      await release();
      await p.says("READY");
      exec("INSERT INTO alone VALUES (2, 'Then')");
      await until(p.log, async () => now().includes("Then"));
      expect(now().toSorted()).toEqual(["New", "Then"]);
    } finally {
      await wait(false);
      await p.stop();
    }
  }, 60_000);
});
