// See late-commits.ts.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, tmpDir, until } from "./cli.ts";
import { titles } from "./late-commits.ts";
import { documents, start } from "./link.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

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

  const standbys = async (names: string): Promise<void> => {
    exec(`ALTER SYSTEM SET synchronous_standby_names = '${names}'`);
    exec("SELECT pg_reload_conf()");
    await Bun.sleep(300);
  };
  const refused = "the database takes this program for one of its standbys";

  test("does not start where commits would wait for it", async () => {
    exec("CREATE TABLE own (id int PRIMARY KEY, title text)");
    exec("INSERT INTO own VALUES (1, 'Row')");
    exec("CREATE PUBLICATION late_own FOR TABLE own");
    // With no more rights than it needs.
    exec("CREATE ROLE follower LOGIN REPLICATION");
    exec("GRANT SELECT ON own TO follower");
    const at = slot("late_own", "own");
    const mapping = { schema: "public", table: "own", id_col: "id", title_col: "title" };
    fs.writeFileSync(path.join(at, "mapping.json"), JSON.stringify(mapping));
    const as = url.replace("//app", "//follower");
    const alone = [
      ...["--url", as, "--slot", "late_own_2", "--publication", "late_own", "--create-slot"],
      ...["--backfill", "--mapping", "mapping.json", "--index-dir", "data", "--print-ready"],
    ];
    try {
      await standbys("ANY 1 (elsewhere, *)");
      for (const p of [
        start("talonsearch", ["serve"], at, as),
        start("talonsearch-pg-cdc", alone, at),
      ]) {
        try {
          await until(p.log, async () => p.process.exitCode !== null);
        } finally {
          await p.stop();
        }
        expect(p.log()).toContain(refused);
        expect(p.log()).toContain("`ANY 1 (elsewhere, *)`. Name only the real standbys there");
      }
      await standbys("");
      const p = start("talonsearch", ["serve"], at, as);
      await p.says("following changes");
      expect(titles(at, "own")).toEqual(["Row"]);
      await p.stop();
    } finally {
      await standbys("");
    }
  }, 60_000);

  test("counts as no copy of the data when it becomes a standby, and says so", async () => {
    exec("CREATE TABLE turned (id int PRIMARY KEY, title text, intro text, body text)");
    exec("CREATE TABLE unfollowed (n int)");
    exec("ALTER TABLE turned ALTER body SET STORAGE EXTERNAL");
    exec("INSERT INTO turned VALUES (1, 'Row', 'before', repeat('long ', 2000))");
    const at = slot("late_turned", "turned", {
      fields: { title: "title", body: ["intro", "body"] },
    });
    const p = start("talonsearch", ["serve"], at, url);
    const times = (text: string): number => p.log().split(text).length - 1;
    try {
      let round = 0;
      for (const [index, change] of [
        // The server releases these by three different positions of a standby.
        ["Two", "INSERT INTO turned VALUES (2, 'Two', '', '')"],
        [undefined, "INSERT INTO unfollowed VALUES (1)"],
        [
          "Three",
          "SET synchronous_commit = remote_write; INSERT INTO turned VALUES (3, 'Three', '', '')",
        ],
        [
          "Four",
          "SET synchronous_commit = remote_apply; INSERT INTO turned VALUES (4, 'Four', '', '')",
        ],
        // This one needs the row itself, which nobody sees before the commit has ended.
        [undefined, "UPDATE turned SET intro = 'after' WHERE id = 1"],
      ] as const) {
        round++;
        await until(p.log, async () => times("following changes") === round);
        // So that it has told the server a position, which makes it a standby that counts.
        exec(`INSERT INTO turned VALUES (${100 + round}, 'Before ${round}', '', '')`);
        const confirmed = `SELECT confirmed_flush_lsn > '${exec("SELECT pg_current_wal_lsn()")}'::pg_lsn - 200 FROM pg_replication_slots WHERE slot_name = 'late_turned'`;
        await until("the position", async () => exec(confirmed) === "t");
        await standbys("*");
        const sql = new Bun.SQL(url, { max: 1 });
        let isDone = false;
        const commit = sql.unsafe(change).then(() => (isDone = true));
        await until(p.log, async () => times(refused) >= round);
        await Bun.sleep(1500);
        expect([change, isDone]).toEqual([change, false]);
        expect(p.process.exitCode).toBeNull();
        await standbys("");
        await commit;
        await sql.close();
        if (index) {
          await until(p.log, async () => titles(at, "turned").includes(index));
        }
      }
      const body = () => documents(path.join(at, "talonsearch-data/turned"))["1"]?.["body"];
      await until(p.log, async () => String(body()).startsWith("after"));
    } finally {
      await standbys("");
      await p.stop();
    }
  }, 120_000);

  test("keeps one name on each connection, whatever the role or the server sets", async () => {
    exec("CREATE TABLE named (id int PRIMARY KEY, title text)");
    exec("CREATE ROLE renamed LOGIN REPLICATION");
    exec("GRANT SELECT ON named TO renamed");
    exec("CREATE PUBLICATION late_named FOR TABLE named");
    exec("ALTER ROLE renamed SET application_name = 'earlier'");
    const at = slot("late_named", "named");
    const p = start("talonsearch", ["serve"], at, url.replace("//app", "//renamed"));
    const sql = new Bun.SQL(url, { max: 1 });
    const commit = async (id: number, isSeen: () => boolean): Promise<() => boolean> => {
      let isDone = false;
      sql.unsafe(`INSERT INTO named VALUES (${id}, 'Row ${id}')`).then(
        () => (isDone = true),
        () => {},
      );
      await until(p.log, async () => isSeen());
      // Longer than the time between two positions that it tells the server.
      await Bun.sleep(2500);
      return () => isDone;
    };
    try {
      await p.says("following changes");
      exec("INSERT INTO named VALUES (1, 'Row 1')");
      const told = "SELECT count(*) FROM pg_stat_replication WHERE flush_lsn IS NOT NULL";
      await until("the position", async () => exec(told) === "1");
      // A connection that is opened from now on would have the other name.
      exec("ALTER ROLE renamed SET application_name = 'later'");
      exec(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = 'renamed' AND backend_type = 'client backend'",
      );
      await standbys("earlier");
      const isDone = await commit(2, () => titles(at, "named").includes("Row 2"));
      expect(isDone()).toBe(false);
      await standbys("");
      await until("the commit", async () => isDone());
      const names = "SELECT string_agg(DISTINCT application_name, ' ') FROM pg_stat_activity";
      expect(exec(`${names} WHERE usename = 'renamed'`)).toBe("talonsearch");
      // By that name it can be a standby, and is none.
      await standbys("TalonSearch");
      // It may notice that before the change comes, and then takes none.
      const isToo = await commit(3, () => p.log().includes(refused));
      expect(isToo()).toBe(false);
      await standbys("");
      await until("the commit", async () => isToo());
    } finally {
      await standbys("");
      await p.stop();
      await sql.close({ timeout: 0 });
    }
  }, 90_000);
});
