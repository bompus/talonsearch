// Rare cases of following MariaDB, in which a change could be skipped or a deleted row stay.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, tmpDir, until } from "./cli.ts";
import { documents, openLink, start, type Program } from "./link.ts";
import { MARIADB_DIR, startMariaDb, type MariaDb } from "./mariadb.ts";

describe.skipIf(!MARIADB_DIR)("MariaDB, rare cases", () => {
  let db: MariaDb;
  let port = 0;
  beforeAll(async () => {
    port = await freePort();
    db = await startMariaDb(path.join(tmpDir, "gaps-db"), port);
  }, 60_000);
  afterAll(() => db.process.kill("SIGKILL"));

  /** Arguments of the follower for tables that each have the columns `id` and `title`. */
  const follower = (dir: string, url: string, ...tables: string[]): string[] => {
    const mapping = tables.map((table) => ({
      ...{ schema: "shop", table, id_col: "id", title_col: "title", index_dir: table },
    }));
    fs.writeFileSync(path.join(dir, "mapping.json"), JSON.stringify(mapping));
    return ["--url", url, "--mapping", "mapping.json", "--index-dir", "data", "--print-ready"];
  };
  const titles = (dir: string): unknown[] =>
    Object.values(documents(dir))
      .map((d) => d["title"])
      .toSorted();

  test("a disconnect before the first saved position skips nothing", async () => {
    db.exec("CREATE TABLE early (id int PRIMARY KEY, title text)");
    const front = await freePort();
    const link = await openLink(front, () => port);
    const dir = project("gaps-early");
    const args = follower(dir, db.url.replace(`:${port}`, `:${front}`), "early");
    const p = start("talonsearch-mysql-cdc", args, dir);
    try {
      await p.says("READY");
      link.to = () => 0;
      link.cut();
      await p.says("reconnecting");
      db.exec("INSERT INTO early VALUES (1, 'Meanwhile')");
      link.to = () => port;
      db.exec("INSERT INTO early VALUES (2, 'Later')");
      const index = path.join(dir, "data/early");
      await until("the later row", async () => titles(index).includes("Later"));
      expect(titles(index)).toEqual(["Later", "Meanwhile"]);
    } finally {
      await p.stop();
      link.close();
    }
  }, 30_000);

  test("a first copy that is started again keeps no row deleted meanwhile", async () => {
    db.exec("CREATE TABLE one (id int PRIMARY KEY, title text)");
    db.exec("CREATE TABLE two (id int PRIMARY KEY, name text)");
    db.exec("INSERT INTO one VALUES (1, 'Kept'), (2, 'Deleted')");
    const dir = project("gaps-copy");
    const args = [...follower(dir, db.url, "one", "two"), "--backfill"];
    const failed = start("talonsearch-mysql-cdc", args, dir);
    await until("the end", async () => failed.process.exitCode !== null);
    expect(failed.log()).toContain("has no column `title`");
    db.exec("DELETE FROM one WHERE id = 2");
    db.exec("ALTER TABLE two CHANGE name title text");
    const p = start("talonsearch-mysql-cdc", args, dir);
    try {
      await p.says("READY");
      db.exec("INSERT INTO one VALUES (3, 'Later')");
      const index = path.join(dir, "data/one");
      await until("the later row", async () => titles(index).includes("Later"));
      expect(titles(index)).toEqual(["Kept", "Later"]);
    } finally {
      await p.stop();
    }
  }, 30_000);

  /** `serve` for one table whose columns are all stored. */
  const served = (table: string, columns: string[]): string =>
    project(`gaps-${table}`, {
      http: "none",
      http_unix: "s.sock",
      indexes: { [table]: { stored: columns, source: { url: "$DATABASE_URL", table } } },
    });

  test("columns that moved keep their values when the binlog names them", async () => {
    db.exec("SET GLOBAL binlog_row_metadata = FULL");
    const p = { now: undefined as ReturnType<typeof start> | undefined };
    try {
      db.exec(`CREATE TABLE moved (id int PRIMARY KEY, title text, y year, a int unsigned, b int,
        f float, e enum('red','green'), g enum('left','right'), s set('x','y'), v set('p','q'))`);
      const dir = served("moved", ["a", "b", "e", "g", "s", "v"]);
      p.now = start("talonsearch", ["serve"], dir, db.url);
      await p.now.says("following changes");
      const row = "'Row', 2026, 4000000000, -5, 1.5, 'green', 'left', 'x,y', 'q'";
      await p.now.stop();
      db.exec(`INSERT INTO moved VALUES (1, ${row})`);
      db.exec(`ALTER TABLE moved MODIFY a int unsigned AFTER b,
        MODIFY e enum('red','green') AFTER g, MODIFY s set('x','y') AFTER v`);
      p.now = start("talonsearch", ["serve"], dir, db.url);
      const index = path.join(dir, "talonsearch-data/moved");
      await until(p.now.log, async () => documents(index)["1"]);
      const wanted = { a: 4000000000, b: -5, e: "green", g: "left", s: "x,y", v: "q" };
      expect(documents(index)["1"]).toMatchObject(wanted);
    } finally {
      await p.now?.stop();
      db.exec("SET GLOBAL binlog_row_metadata = NO_LOG");
    }
  }, 30_000);

  test("a copied row and a followed one read the same", async () => {
    const types: Record<string, string> = {
      ti: "tinyint",
      bo: "tinyint(1)",
      bu: "bigint unsigned",
      de: "decimal(8,3)",
      f: "float",
      d: "double",
      bi: "bit(9)",
      ye: "year",
      da: "date",
      tm: "time(2)",
      dt: "datetime(3)",
      ts: "timestamp NULL",
      ch: "char(5)",
      vc: "varchar(300)",
      bn: "binary(3)",
      e: "enum('it''s','b')",
      s: "set('x','y y','z')",
      j: "json",
      tx: "text",
    };
    const names = Object.keys(types);
    db.exec(
      `CREATE TABLE typed (id int PRIMARY KEY, title text, ${names.map((n) => `${n} ${types[n]}`).join(", ")})`,
    );
    const rows = [
      `-3, 1, 18446744073709551615, -12.5, 0.1, 1e20, b'101000001', 2026, '2026-12-26', '-10:11:12.5', '2026-12-26 10:11:12.125', '2026-12-26 10:11:12', 'ab', 'vc', 'abc', 'it''s', 'x,z', '{"a": 1}', 'tx'`,
      `0, 0, 0, 0, 0, 0, 0, 1970, '0000-00-00', 0, '0000-00-00', '0000-00-00', '', '', 'abc', '', '', '[]', ''`,
    ];
    const insert = (from: number): void =>
      db.exec(
        `SET SESSION sql_mode = ''; INSERT INTO typed VALUES ${rows.map((r, i) => `(${from + i}, 'Row', ${r})`).join(", ")}`,
      );
    insert(1);
    const dir = served("typed", names);
    const p = start("talonsearch", ["serve"], dir, db.url);
    try {
      await p.says("following changes");
      insert(3);
      const index = path.join(dir, "talonsearch-data/typed");
      await until(p.log, async () => documents(index)["4"]);
      const all = documents(index);
      for (const [copied, followed] of [
        ["1", "3"],
        ["2", "4"],
      ] as const) {
        expect({ ...all[followed], id: 0 }).toEqual({ ...all[copied], id: 0 });
      }
    } finally {
      await p.stop();
    }
  }, 30_000);

  test("a TRUNCATE after a comment empties the index too", async () => {
    db.exec("CREATE TABLE tagged (id int PRIMARY KEY, title text)");
    db.exec("INSERT INTO tagged VALUES (1, 'Gone')");
    const dir = served("tagged", []);
    const p = start("talonsearch", ["serve"], dir, db.url);
    try {
      await p.says("following changes");
      db.exec("/* app:shop */ TRUNCATE TABLE tagged");
      db.exec("INSERT INTO tagged VALUES (2, 'Later')");
      const index = path.join(dir, "talonsearch-data/tagged");
      await until(p.log, async () => documents(index)["2"]);
      expect(titles(index)).toEqual(["Later"]);
    } finally {
      await p.stop();
    }
  }, 30_000);

  test("a bit column that marks deleted rows reads the same in a copy", async () => {
    db.exec("CREATE TABLE flagged (id int PRIMARY KEY, title text, deleted bit(1))");
    db.exec("INSERT INTO flagged VALUES (1, 'Kept', b'0'), (2, 'Hidden', b'1')");
    const dir = project("gaps-flagged", {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: {
        flagged: { source: { url: "$DATABASE_URL", table: "flagged", soft_delete: "deleted" } },
      },
    });
    const p = start("talonsearch", ["serve"], dir, db.url);
    try {
      await p.says("following changes");
      const index = path.join(dir, "talonsearch-data/flagged");
      expect(titles(index)).toEqual(["Kept"]);
      db.exec("INSERT INTO flagged VALUES (3, 'Later', b'0'), (4, 'Hidden', b'1')");
      await until(p.log, async () => titles(index).length > 1);
      expect(titles(index)).toEqual(["Kept", "Later"]);
    } finally {
      await p.stop();
    }
  }, 30_000);

  test("rows and positions are read only from the server that is followed", async () => {
    const otherPort = await freePort();
    const other = await startMariaDb(path.join(tmpDir, "gaps-other"), otherPort, 2);
    const front = await freePort();
    // The address leads to the other server for a moment, after the first one has said that it
    // has the table, and who it is.
    let connections = 0;
    const link = await openLink(front, () => (++connections <= 2 ? port : otherPort));
    const dir = served("placed", []);
    const url = db.url.replace(`:${port}`, `:${front}`);
    let p: ReturnType<typeof start> | undefined;
    try {
      for (const [s, title] of [
        [db, "Right"],
        [other, "Wrong"],
      ] as const) {
        s.exec("CREATE TABLE placed (id int PRIMARY KEY, title text)");
        s.exec(`INSERT INTO placed VALUES (1, '${title}')`);
      }
      p = start("talonsearch", ["serve"], dir, url);
      await p.says("another server took over");
      link.to = () => port;
      await p.stop();
      p = start("talonsearch", ["serve"], dir, url);
      await p.says("following changes");
      expect(titles(path.join(dir, "talonsearch-data/placed"))).toEqual(["Right"]);
    } finally {
      await p?.stop();
      link.close();
      other.process.kill("SIGKILL");
    }
  }, 60_000);

  test("a table that was dropped, made again or replaced has only its new rows", async () => {
    const make = (table: string, columns = "id int PRIMARY KEY, title text"): void =>
      db.exec(`CREATE OR REPLACE TABLE ${table} (${columns})`);
    make("again");
    db.exec("INSERT INTO again VALUES (1, 'Gone')");
    const dir = served("again", []);
    const index = path.join(dir, "talonsearch-data/again");
    const p = start("talonsearch", ["serve"], dir, db.url);
    const has = async (...wanted: string[]): Promise<void> => {
      await until(
        () => `${wanted.join()}, not ${titles(index).join()}: ${p.log()}`,
        async () => titles(index).join() === wanted.join(),
      );
    };
    try {
      await p.says("following changes");
      db.exec("DROP TABLE again");
      await has();
      // The columns have changed places too, which their number does not show.
      make("again", "title varchar(9), id int PRIMARY KEY");
      db.exec("INSERT INTO again VALUES ('Made', 2)");
      await has("Made");
      db.exec("INSERT INTO again VALUES ('More', 3)");
      await has("Made", "More");

      // As tools that change a table's columns do it. The binlog has the rows under another name.
      make("again_new");
      db.exec("INSERT INTO again_new VALUES (4, 'Swapped')");
      db.exec("RENAME TABLE again TO again_old, again_new TO again");
      await has("Swapped");
      db.exec("INSERT INTO again_old VALUES ('Archived', 5)");
      db.exec("INSERT INTO again VALUES (6, 'Then')");
      await has("Swapped", "Then");
      db.exec("ALTER TABLE again RENAME TO again_away");
      await has();
      db.exec("ALTER TABLE again_away RENAME TO again");
      await has("Swapped", "Then");
      expect(p.process.exitCode).toBeNull();
    } finally {
      await p.stop();
    }

    // The program for one table alone cannot read it again by itself.
    const alone = project("gaps-replaced");
    const args = [...follower(alone, db.url, "again"), "--backfill"];
    const follow = start("talonsearch-mysql-cdc", args, alone);
    await follow.says("READY");
    make("again_new");
    db.exec("RENAME TABLE again TO again_older, again_new TO again");
    await follow.says("shop.again was replaced (to go on with talonsearch-mysql-cdc, move");
    await until("the end", async () => follow.process.exitCode !== null);
    expect(follow.process.exitCode).not.toBe(0);
  }, 60_000);

  test("rows that leave or come with a partition do so in the index", async () => {
    const part = (columns: string): string =>
      `${columns} PARTITION BY RANGE (id) (PARTITION a VALUES LESS THAN (10),
        PARTITION b VALUES LESS THAN (20), PARTITION c VALUES LESS THAN (30))`;
    db.exec(`CREATE TABLE parts ${part("(id int PRIMARY KEY, title varchar(20))")}`);
    db.exec("CREATE TABLE beside (id int PRIMARY KEY, title varchar(20))");
    db.exec("INSERT INTO parts VALUES (1, 'A'), (11, 'B'), (21, 'C')");
    db.exec("INSERT INTO beside VALUES (22, 'Beside')");
    const dir = served("parts", []);
    const index = path.join(dir, "talonsearch-data/parts");
    const p = start("talonsearch", ["serve"], dir, db.url);
    try {
      await p.says("following changes");
      for (const [change, left] of [
        ["TRUNCATE PARTITION a", ["B", "C"]],
        ["DROP PARTITION b", ["C"]],
        ["EXCHANGE PARTITION c WITH TABLE beside", ["Beside"]],
      ] as const) {
        db.exec(`ALTER TABLE parts ${change}`);
        await until(
          () => `${change}, not ${titles(index).join()}: ${p.log()}`,
          async () => titles(index).join() === left.join(),
        );
      }
      // Several at once, with no change of a row between them.
      db.exec("ALTER TABLE parts TRUNCATE PARTITION a; ALTER TABLE parts TRUNCATE PARTITION c");
      await until(p.log, async () => titles(index).length === 0);
      db.exec("INSERT INTO parts VALUES (2, 'After')");
      await until(p.log, async () => titles(index).join() === "After");
      expect(p.process.exitCode).toBeNull();
    } finally {
      await p.stop();
    }
  }, 60_000);

  test("an XA transaction stops the program only when it changes a followed table", async () => {
    db.exec("CREATE TABLE phases (id int PRIMARY KEY, title text)");
    db.exec("CREATE TABLE phases_other (id int PRIMARY KEY)");
    const dir = served("phases", []);
    const index = path.join(dir, "talonsearch-data/phases");
    const xa = (id: string, change: string, end: string): void =>
      db.exec(`XA START '${id}'; ${change}; XA END '${id}'; ${end}`);
    let p = start("talonsearch", ["serve"], dir, db.url);
    try {
      await p.says("following changes");
      const other = "INSERT INTO phases_other VALUES";
      xa("a", `${other} (1)`, "XA PREPARE 'a'; XA COMMIT 'a'");
      xa("b", `${other} (2)`, "XA PREPARE 'b'; XA ROLLBACK 'b'");
      xa("c", "INSERT INTO phases VALUES (1, 'One phase')", "XA COMMIT 'c' ONE PHASE");
      await until(p.log, async () => titles(index).join() === "One phase");
      expect(p.log()).not.toContain("XA");

      xa("d", "INSERT INTO phases VALUES (2, 'Two phases')", "XA PREPARE 'd'; XA COMMIT 'd'");
      await until(p.log, async () => p.process.exitCode !== null);
      expect(p.log()).toContain("the XA transaction X'64',X'',1 changes a followed table");
      // As it says.
      const data = path.join(dir, "talonsearch-data");
      const saved = fs.readdirSync(data).filter((f) => /^\.mysql-.*\.checkpoint$/.test(f));
      expect(saved).toHaveLength(1);
      saved.forEach((f) => fs.rmSync(path.join(data, f)));
      p = start("talonsearch", ["serve"], dir, db.url);
      await p.says("following changes");
      expect(titles(index)).toEqual(["One phase", "Two phases"]);
    } finally {
      await p.stop();
    }
  }, 60_000);

  test("a BINARY column is refused as the ID", async () => {
    db.exec("CREATE TABLE padded (id binary(4) PRIMARY KEY, title text)");
    db.exec("INSERT INTO padded VALUES ('ab', 'Row')");
    const dir = project("gaps-padded");
    const args = [...follower(dir, db.url, "padded"), "--backfill"];
    const p = start("talonsearch-mysql-cdc", args, dir);
    await until("the end", async () => p.process.exitCode !== null);
    expect(p.process.exitCode).not.toBe(0);
    expect(p.log()).toContain("shop.padded: the ID column id is binary(4)");
  }, 30_000);

  // Its files then have their first names again, and an old position can be the start of an event in one.
  test("a binlog that begins again is noticed, while a table is read and later", async () => {
    db.exec("CREATE TABLE begun (id int PRIMARY KEY, title text)");
    db.exec("CREATE TABLE slowed (id int PRIMARY KEY, title text)");
    db.exec("CREATE TABLE pad (id int PRIMARY KEY)");
    db.exec("INSERT INTO begun VALUES (1, 'before')");
    db.exec("INSERT INTO slowed VALUES (1, 'row')");
    let next = 10;
    /** So that all of the same number end at the same position. */
    const begin = (events: number): void => {
      db.exec("RESET MASTER");
      for (let i = 0; i < events; i++) {
        db.exec(`INSERT INTO pad VALUES (${++next})`);
      }
    };
    const url = "$DATABASE_URL";
    const slow = "SELECT id, title FROM slowed WHERE SLEEP(3) = 0";
    const dir = project("gaps-reset", {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: {
        a: { source: { url, table: "begun" } },
        b: { source: { url, query: slow, follow: { slowed: "id" } } },
      },
    });
    const has = async (p: Program, title: string): Promise<void> => {
      const index = path.join(dir, "talonsearch-data/a");
      await until(p.log, async () => titles(index).join() === title);
    };
    begin(9);
    // A file that is as new as the position is taken for another one.
    await Bun.sleep(1100);
    let p = start("talonsearch", ["serve"], dir, db.url);
    try {
      await p.says("`a` filled from");
      db.exec("UPDATE begun SET title = 'during' WHERE id = 1");
      begin(9);
      expect(p.log()).not.toContain("`b` filled from");
      await p.says("following changes");
      await has(p, "during");
      const [first] = p.log().split("reading the tables again");
      expect(first).not.toBe(p.log());
      expect(first).not.toContain("following changes");

      begin(5);
      await p.stop();
      p = start("talonsearch", ["serve"], dir, db.url);
      await p.says("following changes");
      await Bun.sleep(1500);
      await p.stop();
      db.exec("UPDATE begun SET title = 'later' WHERE id = 1");
      begin(5);
      p = start("talonsearch", ["serve"], dir, db.url);
      await p.says("following changes");
      await has(p, "later");
    } finally {
      await p.stop();
    }
  }, 60_000);

  test("the position is saved soon after the last change", async () => {
    db.exec("CREATE TABLE quiet (id int PRIMARY KEY, title text)");
    const dir = served("quiet", []);
    const p = start("talonsearch", ["serve"], dir, db.url);
    const data = path.join(dir, "talonsearch-data");
    try {
      await p.says("following changes");
      const file = fs.readdirSync(data).find((f) => f.endsWith(".checkpoint")) ?? "";
      const saved = (): string => fs.readFileSync(path.join(data, file), "utf8");
      for (let i = 1; i <= 5; i++) {
        const before = saved();
        db.exec(
          `INSERT INTO quiet VALUES (${2 * i}, 'One'); INSERT INTO quiet VALUES (${2 * i + 1}, 'Two')`,
        );
        await until(
          "the row",
          async () => String(2 * i + 1) in documents(path.join(data, "quiet")),
        );
        await Bun.sleep(400);
        const now = saved();
        expect(now).not.toBe(before);
        await Bun.sleep(150);
        expect(saved()).toBe(now);
      }
    } finally {
      await p.stop();
    }
    const again = start("talonsearch", ["serve"], dir, db.url);
    await again.says("following changes");
    expect(Object.keys(documents(path.join(data, "quiet")))).toHaveLength(10);
    await again.stop();
  }, 30_000);

  test("a program killed again and again while rows change ends with the right ones", async () => {
    db.exec("CREATE TABLE storm (id int PRIMARY KEY, title varchar(20))");
    db.exec("CREATE TABLE storm_other (id int PRIMARY KEY, n int)");
    db.exec("INSERT INTO storm_other VALUES (1, 0)");
    const dir = served("storm", []);
    const index = path.join(dir, "talonsearch-data/storm");
    const sql = new Bun.SQL(db.url.replace(/\?.*/, ""), { max: 3 });
    let isOver = false;
    let n = 0;
    const write = async (): Promise<void> => {
      while (!isOver) {
        const id = 1 + Math.floor(Math.random() * 300);
        const change = ++n % 4;
        await sql.unsafe(
          change === 0
            ? `DELETE FROM storm WHERE id = ${id}`
            : change === 1
              ? "UPDATE storm_other SET n = n + 1"
              : `REPLACE INTO storm VALUES (${id}, 'v${n}')`,
        );
      }
    };
    let p = start("talonsearch", ["serve"], dir, db.url);
    try {
      await p.says("following changes");
      const writers = [write(), write()];
      for (let i = 0; i < 6; i++) {
        await Bun.sleep(200 + Math.random() * 300);
        const gone = new Promise((done) => p.process.once("exit", done));
        p.process.kill("SIGKILL");
        await gone;
        p = start("talonsearch", ["serve"], dir, db.url);
        await p.says("following changes");
        expect(p.log()).not.toContain("filled from");
      }
      isOver = true;
      await Promise.all(writers);
      await sql.unsafe("REPLACE INTO storm VALUES (1000, 'last')");
      await until(p.log, async () => "1000" in documents(index));
      const rows = (await sql.unsafe("SELECT id, title FROM storm")) as {
        id: number;
        title: string;
      }[];
      const byId = (pairs: [string, unknown][]) => Object.fromEntries(pairs);
      expect(byId(Object.entries(documents(index)).map(([id, d]) => [id, d["title"]]))).toEqual(
        byId(rows.map(({ id, title }) => [String(id), title])),
      );
    } finally {
      isOver = true;
      await p.stop();
      await sql.close();
    }
  }, 60_000);
});
