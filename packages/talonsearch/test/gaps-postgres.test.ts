// Rare cases of following PostgreSQL, in which a change could be skipped or a deleted row stay.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, run, tmpDir, until } from "./cli.ts";
import { documents, openLink, start } from "./link.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

describe.skipIf(!PG_BIN)("PostgreSQL, rare cases", () => {
  const started: string[] = [];
  const server = async (name: string, settings = "") => {
    const dir = path.join(tmpDir, `gaps-${name}`);
    const port = await freePort();
    pgInit(dir, port, settings);
    started.push(dir);
    pgCtl(dir, "start");
    const url = `postgres://app@127.0.0.1:${port}/postgres`;
    return {
      ...{ dir, port, url },
      exec: (sql: string) => pgRun("psql", [url, "-qAtv", "ON_ERROR_STOP=1", "-c", sql]),
    };
  };
  let db: Awaited<ReturnType<typeof server>>;
  beforeAll(async () => {
    db = await server("db");
  }, 60_000);
  afterAll(() => started.forEach((dir) => pgCtl(dir, "-m", "immediate", "stop")));

  /** For others, as the server has room for ten. A program that has just ended may still hold it. */
  const dropSlot = (name: string): Promise<boolean> =>
    until(`the slot ${name} to be free`, async () => {
      db.exec(
        `SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name = '${name}'`,
      );
      return true;
    });
  /** `serve` for tables that share a slot of their own. */
  const served = (slot: string, ...tables: string[]): string =>
    project(`gaps-${slot}`, {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: Object.fromEntries(
        tables.map((table) => [
          table,
          { source: { url: "$DATABASE_URL", table, slot, publication: slot } },
        ]),
      ),
    });
  const titles = (dir: string, index: string): unknown[] =>
    Object.values(documents(path.join(dir, "talonsearch-data", index)))
      .map((d) => d["title"])
      .toSorted();

  test("a partitioned table is followed as a whole", async () => {
    db.exec(`CREATE TABLE parts (id int PRIMARY KEY, title text) PARTITION BY RANGE (id);
      CREATE TABLE parts_1 PARTITION OF parts FOR VALUES FROM (0) TO (100);
      CREATE TABLE parts_2 PARTITION OF parts FOR VALUES FROM (100) TO (200);
      INSERT INTO parts VALUES (1, 'First')`);
    const dir = served("whole", "parts");
    let p = start("talonsearch", ["serve"], dir, db.url);
    const has = async (...wanted: string[]): Promise<void> => {
      await until(
        () => `${wanted.join()} in ${titles(dir, "parts").join()}: ${p.log()}`,
        async () => titles(dir, "parts").join() === wanted.join(),
      );
    };
    try {
      await p.says("following changes");
      db.exec("INSERT INTO parts VALUES (2, 'Second'), (101, 'Third')");
      await has("First", "Second", "Third");
      // To another partition.
      db.exec("UPDATE parts SET id = 102, title = 'Moved' WHERE id = 2");
      await has("First", "Moved", "Third");
      db.exec("DELETE FROM parts_1");
      await has("Moved", "Third");
      expect(p.log()).not.toContain("must be read again");
      await p.stop();
      p = start("talonsearch", ["serve"], dir, db.url);
      await p.says("following changes");
      db.exec("INSERT INTO parts VALUES (3, 'Again')");
      await has("Again", "Moved", "Third");
      expect(p.log()).not.toContain("must be read again");
      await p.stop();
      // The whole and a part of it cannot have their own names at the same time, which is said before
      // anything is made. Nor can a part that has parts of its own, beside the whole.
      db.exec(`CREATE TABLE parts_3 PARTITION OF parts FOR VALUES FROM (200) TO (300) PARTITION BY RANGE (id);
        CREATE TABLE parts_3a PARTITION OF parts_3 FOR VALUES FROM (200) TO (250)`);
      const own = (part: string) => `Give public.${part} its own \`publication\` and \`slot\``;
      for (const slot of ["whole", "fresh"]) {
        for (const part of ["parts_1", "parts_3"]) {
          const both = run(served(slot, "parts", part), ["serve"], { DATABASE_URL: db.url });
          expect([both.code, both.err]).toEqual([1, expect.stringContaining(own(part))]);
          expect(both.err).not.toContain("ALTER PUBLICATION");
        }
      }
      expect(db.exec("SELECT count(*) FROM pg_publication WHERE pubname = 'fresh'")).toBe("0");
      expect(db.exec("SELECT count(*) FROM pg_replication_slots WHERE slot_name = 'fresh'")).toBe(
        "0",
      );
      const alone = run(served("whole", "parts_3"), ["check"], { DATABASE_URL: db.url });
      expect(alone.out).toContain(own("parts_3"));
    } finally {
      await p.stop();
      await dropSlot("whole");
    }
  }, 60_000);

  test("a query follows a partitioned table as a whole", async () => {
    db.exec(`CREATE TABLE orders (id int PRIMARY KEY, title text);
      CREATE TABLE lines (id int, day int, order_id int, sku text, PRIMARY KEY (id, day)) PARTITION BY RANGE (day);
      CREATE TABLE lines_1 PARTITION OF lines FOR VALUES FROM (0) TO (100);
      CREATE TABLE lines_2 PARTITION OF lines FOR VALUES FROM (100) TO (200);
      INSERT INTO orders VALUES (1, 'One'), (2, 'Two'); INSERT INTO lines VALUES (1, 1, 1, 'a')`);
    const dir = project("gaps-lines", {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: {
        orders: {
          source: {
            ...{ url: "$DATABASE_URL", slot: "lines", publication: "lines" },
            query:
              "SELECT id, title || (SELECT coalesce(string_agg(' ' || sku, '' ORDER BY id), '') FROM lines l WHERE l.order_id = o.id) AS title FROM orders o",
            follow: { orders: "id", lines: "order_id" },
          },
        },
      },
    });
    // A partition tells by itself what a deleted row had.
    db.exec("ALTER TABLE lines REPLICA IDENTITY FULL; ALTER TABLE lines_1 REPLICA IDENTITY FULL");
    const refused = run(dir, ["check"], { DATABASE_URL: db.url }).json.indexes[0].follow.problems;
    expect(refused).toEqual([
      expect.stringContaining('ALTER TABLE "public"."lines_2" REPLICA IDENTITY FULL'),
    ]);
    db.exec("ALTER TABLE lines_2 REPLICA IDENTITY FULL");
    // One piece of advice, and it helps.
    db.exec("CREATE PUBLICATION lines FOR TABLE orders, lines");
    const { problems } = run(dir, ["check"], { DATABASE_URL: db.url }).json.indexes[0].follow;
    expect(problems).toEqual([expect.stringContaining("publish_via_partition_root = true")]);
    db.exec(problems[0].split("Run as its owner: ")[1].split(". Or")[0]);
    const p = start("talonsearch", ["serve"], dir, db.url);
    const has = (...wanted: string[]) =>
      until(
        () => `${wanted.join()} in ${titles(dir, "orders").join()}: ${p.log()}`,
        async () => titles(dir, "orders").join() === wanted.join(),
      );
    try {
      await p.says("following changes");
      await has("One a", "Two");
      db.exec("INSERT INTO lines VALUES (2, 101, 1, 'b')");
      await has("One a b", "Two");
      db.exec("UPDATE lines SET order_id = 2 WHERE id = 1");
      await has("One b", "Two a");
      // To another partition, and to another order.
      db.exec("UPDATE lines SET day = 5, order_id = 2 WHERE id = 2");
      await has("One", "Two a b");
      db.exec("DELETE FROM lines WHERE id = 1");
      await has("One", "Two b");
      db.exec("TRUNCATE lines");
      await has("One", "Two");
      expect(p.log()).not.toContain("comparing everything");
    } finally {
      await p.stop();
      await dropSlot("lines");
    }
  }, 60_000);

  test("an owner's statement from `check` is all that is missing", async () => {
    db.exec(`CREATE TABLE theirs (id int PRIMARY KEY, title text) PARTITION BY RANGE (id);
      CREATE TABLE theirs_1 PARTITION OF theirs FOR VALUES FROM (0) TO (100);
      CREATE TABLE more (id int PRIMARY KEY, title text);
      INSERT INTO theirs VALUES (1, 'First'); CREATE ROLE guest LOGIN REPLICATION;
      GRANT SELECT ON theirs, theirs_1, more TO guest`);
    const follow = { theirs: "id", more: "id" };
    const query = "SELECT id, title FROM theirs";
    const dir = project("gaps-theirs", {
      indexes: {
        t: { source: { url: "$DATABASE_URL", query, follow, slot: "t", publication: "of_t" } },
      },
    });
    const env = { DATABASE_URL: db.url.replace("app@", "guest@") };
    const problems = (): string[] => run(dir, ["check"], env).json.indexes[0].follow.problems;
    const [create, ...none] = problems();
    expect([create, none]).toEqual([
      expect.stringContaining("does not own public.more, public.theirs,"),
      [],
    ]);
    db.exec(create!.split("Run as the owner: ")[1]!);
    expect(problems()).toEqual([]);
    // With the table in it, but the other way round, there is one thing to do.
    db.exec(`DROP PUBLICATION of_t; CREATE PUBLICATION of_t FOR TABLE theirs, more`);
    const wrong = problems();
    expect(wrong).toEqual([
      expect.stringContaining('ALTER PUBLICATION "of_t" SET (publish_via_partition_root = true)'),
    ]);
    // With another table only, the rest is added to it.
    db.exec("DROP PUBLICATION of_t; CREATE PUBLICATION of_t FOR TABLE more");
    db.exec("ALTER PUBLICATION of_t SET (publish_via_partition_root = true)");
    const [add] = problems();
    expect(add).toContain('ALTER PUBLICATION "of_t" ADD TABLE "public"."theirs"');
    db.exec(add!.split("Run as the owner: ")[1]!);
    expect(problems()).toEqual([]);
  });

  test("a publication that others make at the same moment is looked at again", async () => {
    db.exec(`CREATE TABLE items (id int PRIMARY KEY, title text);
      CREATE TABLE split (id int PRIMARY KEY, title text) PARTITION BY RANGE (id);
      CREATE TABLE split_1 PARTITION OF split FOR VALUES FROM (0) TO (100)`);
    for (const [name, made, table, refused] of [
      ["race_a", "items", "split", "sends the changes of public.split under the names"],
      [
        "race_b",
        "split WITH (publish_via_partition_root = true)",
        "split_1",
        "split_1, a partition",
      ],
      ["race_c", "split WITH (publish_via_partition_root = true)", "items", undefined],
    ] as const) {
      // The other one has made it and not yet committed, so `serve` cannot see it and tries the same.
      const other = new Bun.SQL(db.url, { max: 1 });
      const dir = served(name, table);
      let p: ReturnType<typeof start> | undefined;
      try {
        await other.begin(async (tx) => {
          await tx.unsafe(`CREATE PUBLICATION ${name} FOR TABLE ${made}`);
          const serve = start("talonsearch", ["serve"], dir, db.url);
          p = serve;
          const waits = `SELECT count(*) FROM pg_stat_activity
            WHERE wait_event_type = 'Lock' AND query LIKE 'CREATE PUBLICATION "${name}"%'`;
          await until(serve.log, async () => db.exec(waits).trim() !== "0");
        });
        if (refused) {
          await until(p!.log, async () => p!.process.exitCode !== null);
          expect([p!.process.exitCode, p!.log()]).toEqual([1, expect.stringContaining(refused)]);
          expect(p!.log()).toContain(`give public.${table} its own \`publication\` and \`slot\``);
          expect(p!.log()).not.toContain("following changes");
        } else {
          await p!.says("following changes");
          db.exec("INSERT INTO items VALUES (1, 'Arrived')");
          await until(p!.log, async () => titles(dir, table).join() === "Arrived");
        }
      } finally {
        await p?.stop();
        await other.close();
        await dropSlot(name);
      }
    }
  }, 60_000);

  test("a change that comes under another name is noticed, whenever that began", async () => {
    db.exec(`CREATE TABLE tree (id int PRIMARY KEY, title text) PARTITION BY RANGE (id);
      CREATE TABLE tree_1 PARTITION OF tree FOR VALUES FROM (0) TO (100);
      INSERT INTO tree VALUES (1, 'First')`);
    const set = (on: boolean): void =>
      void db.exec(`ALTER PUBLICATION tree SET (publish_via_partition_root = ${on})`);
    for (const [table, right] of [
      ["tree_1", false],
      ["tree", true],
    ] as const) {
      db.exec(
        `CREATE PUBLICATION tree FOR TABLE tree WITH (publish_via_partition_root = ${right})`,
      );
      const dir = served("tree", table);
      const env = { DATABASE_URL: db.url };
      let p = start("talonsearch", ["serve"], dir, db.url);
      const has = (title: string) =>
        until(
          () => `${title} in ${titles(dir, table).join()}: ${p.log()}`,
          async () => titles(dir, table).join() === title,
        );
      const change = (title: string): void =>
        void db.exec(`UPDATE tree SET title = '${title}' WHERE id = 1`);
      try {
        await p.says("following changes");
        change("Before");
        await has("Before");
        // Somebody sets it, and sets it back before anyone could look.
        db.exec(`ALTER PUBLICATION tree SET (publish_via_partition_root = ${!right});
          UPDATE tree SET title = 'x' WHERE id = 1`);
        set(!right);
        change("Between");
        set(right);
        await has("Between");
        expect(p.log()).toContain(`changes of public.${table} came under the name`);
        change("After");
        await has("After");

        // The same while nobody looks.
        await p.stop();
        set(!right);
        change("Asleep");
        set(right);
        p = start("talonsearch", ["serve"], dir, db.url);
        await has("Asleep");

        // While it stays set like that, this ends, and what `check` says is all there is to do.
        await p.says("following changes");
        set(!right);
        change("Wrong");
        await until(p.log, async () => p.process.exitCode !== null);
        const fix = `ALTER PUBLICATION "tree" SET (publish_via_partition_root = ${right})`;
        expect([p.process.exitCode, p.log()]).toEqual([1, expect.stringContaining(fix)]);
        const { error } = run(dir, ["check"], env).json.indexes[0];
        expect(error).toContain(fix);
        db.exec(fix);
        p = start("talonsearch", ["serve"], dir, db.url);
        await has("Wrong");
      } finally {
        await p.stop();
        await dropSlot("tree");
        db.exec("DROP PUBLICATION tree");
      }
    }
  }, 90_000);

  test("a partition is not lost when another group follows the whole table later", async () => {
    db.exec(`CREATE TABLE later (id int PRIMARY KEY, title text) PARTITION BY RANGE (id);
      CREATE TABLE later_1 PARTITION OF later FOR VALUES FROM (0) TO (100);
      CREATE TABLE later_plain (id int PRIMARY KEY, title text);
      CREATE PUBLICATION later FOR TABLE later_1 WITH (publish_via_partition_root = true)`);
    const of = (name: string, table: string): string =>
      project(`gaps-later-${name}`, {
        ...{ http: "none", http_unix: "s.sock" },
        indexes: {
          [table]: {
            source: { url: "$DATABASE_URL", table, slot: `later_${name}`, publication: "later" },
          },
        },
      });
    const [leafDir, rootDir] = [of("leaf", "later_1"), of("root", "later")];
    const leaf = start("talonsearch", ["serve"], leafDir, db.url);
    let root: ReturnType<typeof start> | undefined;
    try {
      await leaf.says("following changes");
      db.exec("INSERT INTO later VALUES (1, 'One')");
      await until(leaf.log, async () => titles(leafDir, "later_1").join() === "One");
      root = start("talonsearch", ["serve"], rootDir, db.url);
      await root.says("following changes");
      db.exec("INSERT INTO later VALUES (2, 'Two')");
      await until(root.log, async () => titles(rootDir, "later").join() === "One,Two");
      await until(leaf.log, async () => leaf.process.exitCode !== null);
      expect(leaf.log()).toContain("give public.later_1 its own `publication` and `slot`");
    } finally {
      await leaf.stop();
      await root?.stop();
      await dropSlot("later_leaf");
      await dropSlot("later_root");
    }
    // `check` sees it beforehand, also with a publication that is not there yet.
    const both = project("gaps-later-both", {
      indexes: Object.fromEntries(
        ["later_1", "later", "later_plain"].map((table) => [
          table,
          { source: { url: "$DATABASE_URL", table, slot: table, publication: "later_new" } },
        ]),
      ),
    });
    const { indexes } = run(both, ["check"], { DATABASE_URL: db.url }).json;
    const own = expect.stringContaining("Give public.later_1 its own `publication` and `slot`");
    expect(indexes.map((i: { error?: string }) => i.error)).toEqual([own, own, undefined]);
  }, 60_000);

  test("groups that share a new publication make one that suits them all", async () => {
    db.exec(`CREATE TABLE single (id int PRIMARY KEY, title text);
      CREATE TABLE multi (id int PRIMARY KEY, title text) PARTITION BY RANGE (id);
      CREATE TABLE multi_1 PARTITION OF multi FOR VALUES FROM (0) TO (100)`);
    // The slots a and b, so each table is that of the first group once.
    const of = (publication: string, ...tables: string[]): string =>
      project(`gaps-${publication}`, {
        ...{ http: "none", http_unix: "s.sock" },
        indexes: Object.fromEntries(
          tables.map((table, i) => {
            const slot = `${publication}_${"ab"[i]}`;
            return [table, { source: { url: "$DATABASE_URL", table, slot, publication } }];
          }),
        ),
      });
    for (const [publication, tables] of [
      ["both", ["single", "multi"]],
      ["turned", ["multi", "single"]],
    ] as const) {
      const dir = of(publication, ...tables);
      const p = start("talonsearch", ["serve"], dir, db.url);
      try {
        for (const table of tables) {
          await p.says(`following changes for ${table}`);
        }
        db.exec("INSERT INTO single VALUES (1, 'One'); INSERT INTO multi VALUES (1, 'One')");
        for (const table of tables) {
          await until(p.log, async () => titles(dir, table).join() === "One");
        }
      } finally {
        await p.stop();
        await dropSlot(`${publication}_a`);
        await dropSlot(`${publication}_b`);
        db.exec("TRUNCATE single, multi");
      }
    }
    // The whole and its part need two, which is said before anything is made.
    const refused = run(of("neither", "multi", "multi_1"), ["serve"], { DATABASE_URL: db.url });
    const own = "Give public.multi_1 its own `publication` and `slot`";
    expect([refused.code, refused.err]).toEqual([1, expect.stringContaining(own)]);
    const made = `SELECT (SELECT count(*) FROM pg_publication WHERE pubname = 'neither')
      + (SELECT count(*) FROM pg_replication_slots WHERE slot_name LIKE 'neither%')`;
    expect(db.exec(made)).toBe("0");
  }, 60_000);

  test("a publication that sends the changes of a partition under another name is refused", async () => {
    db.exec(`CREATE TABLE named (id int PRIMARY KEY, title text) PARTITION BY RANGE (id);
      CREATE TABLE named_1 PARTITION OF named FOR VALUES FROM (0) TO (100);
      INSERT INTO named VALUES (1, 'First')`);
    for (const [slot, table, viaRoot] of [
      ["leaf", "named_1", false],
      ["root", "named", true],
    ] as const) {
      const set = (on: boolean) => `(publish_via_partition_root = ${on})`;
      db.exec(`CREATE PUBLICATION ${slot} FOR TABLE named WITH ${set(viaRoot)}`);
      const dir = served(slot, table);
      const change = `ALTER PUBLICATION "${slot}" SET ${set(!viaRoot)}`;
      // Another index of the group, which only looks again after 15 minutes.
      const file = path.join(dir, "talonsearch.json");
      const config = JSON.parse(fs.readFileSync(file, "utf8"));
      config.indexes.joined = {
        source: {
          ...{ url: "$DATABASE_URL", slot, publication: slot },
          ...{ query: `SELECT id, title FROM ${table}`, follow: { [table]: "id" } },
        },
      };
      fs.writeFileSync(file, JSON.stringify(config));
      let p = start("talonsearch", ["serve"], dir, db.url);
      try {
        await p.says("following changes");
        await p.stop();
        // Someone changes it while the index is not looked after.
        db.exec(change);
        db.exec(`UPDATE named SET title = 'Under another name, ${slot}' WHERE id = 1`);
        for (const command of ["check", "serve"]) {
          const r = run(dir, [command], { DATABASE_URL: db.url });
          const fix = `ALTER PUBLICATION \\"${slot}\\" SET ${set(viaRoot)}`;
          const said = command === "check" ? fix : fix.replaceAll("\\", "");
          expect([r.code, r.out + r.err]).toEqual([1, expect.stringContaining(said)]);
        }
        // What was sent in vain is read again.
        db.exec(change.replace(set(!viaRoot), set(viaRoot)));
        p = start("talonsearch", ["serve"], dir, db.url);
        await p.says("following changes");
        for (const index of [table, "joined"]) {
          await until(
            p.log,
            async () => titles(dir, index).join() === `Under another name, ${slot}`,
          );
        }
        db.exec("UPDATE named SET title = 'Arrived' WHERE id = 1");
        for (const index of [table, "joined"]) {
          await until(p.log, async () => titles(dir, index).join() === "Arrived");
        }
      } finally {
        await p.stop();
        await dropSlot(slot);
      }
    }
  }, 60_000);

  test("a renamed table no longer writes to the index of its old name", async () => {
    db.exec("CREATE TABLE live (id int PRIMARY KEY, title text)");
    db.exec("CREATE TABLE beside (id int PRIMARY KEY, title text)");
    db.exec("INSERT INTO live VALUES (1, 'First')");
    const dir = served("renamed", "live", "beside");
    const p = start("talonsearch", ["serve"], dir, db.url);
    try {
      await p.says("following changes");
      db.exec("INSERT INTO live VALUES (2, 'Second')");
      await until(p.log, async () => titles(dir, "live").length === 2);
      db.exec("ALTER TABLE live RENAME TO archive");
      db.exec("CREATE TABLE live (id int PRIMARY KEY, title text)");
      db.exec("ALTER PUBLICATION renamed ADD TABLE live");
      db.exec("INSERT INTO live VALUES (3, 'Third')");
      db.exec("TRUNCATE archive");
      db.exec("INSERT INTO archive VALUES (4, 'Archived')");
      db.exec("INSERT INTO beside VALUES (1, 'Last')");
      await until(p.log, async () => titles(dir, "beside").length === 1);
      await until(p.log, async () => titles(dir, "live").join() === "Third");
      expect(titles(dir, "live")).toEqual(["Third"]);
    } finally {
      await p.stop();
    }
  }, 30_000);

  test("a table that was dropped and made again is read again", async () => {
    db.exec("CREATE TABLE again (id int PRIMARY KEY, title text)");
    db.exec("CREATE TABLE other (id int PRIMARY KEY, title text)");
    db.exec("INSERT INTO again VALUES (1, 'Gone')");
    const dir = served("made_again", "again", "other");
    let p = start("talonsearch", ["serve"], dir, db.url);
    try {
      await p.says("following changes");
      db.exec("DROP TABLE again");
      db.exec("CREATE TABLE again (id int PRIMARY KEY, title text)");
      db.exec("INSERT INTO again VALUES (2, 'New')");
      // Another table moves the slot past it.
      db.exec("INSERT INTO other VALUES (1, 'Other')");
      await until(p.log, async () => titles(dir, "other").length === 1);
      await p.stop();
      p = start("talonsearch", ["serve"], dir, db.url);
      await p.says("following changes");
      db.exec("INSERT INTO again VALUES (3, 'Later')");
      await until(p.log, async () => titles(dir, "again").includes("Later"));
      expect(titles(dir, "again")).toEqual(["Later", "New"]);
    } finally {
      await p.stop();
    }
  }, 30_000);

  test("databases of one server do not take each other's slot", async () => {
    const at = (name: string) => db.url.replace(/postgres$/, encodeURIComponent(name));
    const exec = (name: string, sql: string) =>
      pgRun("psql", [at(name), "-qAtv", "ON_ERROR_STOP=1", "-c", sql]);
    const source = (more: object = {}) => ({ url: "$DATABASE_URL", table: "t", ...more });
    const folder = (name: string, more?: object): string =>
      project(`gaps-slot-${name}`, {
        ...{ http: "none", http_unix: "s.sock" },
        indexes: { t: { source: source(more) } },
      });
    // The second one's name cannot be part of that of a slot.
    const names = ["shop", "My Shop"];
    const running = [];
    try {
      for (const [i, name] of names.entries()) {
        db.exec(`CREATE DATABASE "${name}"`);
        exec(name, "CREATE TABLE t (id int PRIMARY KEY, title text)");
        const p = start("talonsearch", ["serve"], folder(String(i)), at(name));
        running.push(p);
        await p.says("following changes");
      }
      for (const [i, name] of names.entries()) {
        exec(name, `INSERT INTO t VALUES (1, 'Of ${name}')`);
        const dir = folder(String(i));
        await until(running[i]!.log, async () => titles(dir, "t").includes(`Of ${name}`));
      }
      const slots = db.exec("SELECT slot_name FROM pg_replication_slots WHERE database ~* 'shop'");
      expect(slots.split("\n").toSorted()).toEqual([
        expect.stringMatching(/^talonsearch_my_shop_[0-9a-f]{8}$/),
        "talonsearch_shop",
      ]);

      // A name that was set by hand can still be taken. Both commands say by whom, and what to do.
      db.exec("SELECT pg_create_physical_replication_slot('standby')");
      exec("shop", "SELECT pg_create_logical_replication_slot('theirs', 'test_decoding')");
      const taken: [string, string][] = [
        ["talonsearch_my_shop", "belongs to the database `My Shop`"],
        ["standby", "belongs to a standby of the server"],
        ["theirs", "with the plugin `test_decoding`"],
      ];
      for (const [slot, why] of taken) {
        const name = slots.split("\n").find((s) => s.startsWith(slot)) ?? slot;
        const follow = { table: undefined, query: "SELECT id, title FROM t", follow: { t: "id" } };
        for (const more of [{}, follow]) {
          const dir = folder("taken", { slot: name, ...more });
          for (const command of ["check", "serve"]) {
            const r = run(dir, [command], { DATABASE_URL: at("shop") });
            expect([r.code, r.out + r.err]).toEqual([1, expect.stringContaining(why)]);
            expect(r.out + r.err).toContain("which then uses `talonsearch_shop`");
          }
        }
      }
    } finally {
      await Promise.all(running.map((p) => p.stop()));
      // A server has room for ten.
      db.exec(
        "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name IN ('standby', 'theirs') OR slot_name LIKE 'talonsearch_%shop%'",
      );
    }
  }, 60_000);

  test("rows are read only from the server whose changes are followed", async () => {
    const other = await server("other");
    for (const s of [db, other]) {
      s.exec("CREATE TABLE placed (id int PRIMARY KEY, title text)");
    }
    db.exec("INSERT INTO placed VALUES (1, 'Right')");
    other.exec("INSERT INTO placed VALUES (1, 'Wrong')");
    other.exec("CREATE PUBLICATION placed FOR TABLE placed");
    other.exec("SELECT pg_create_logical_replication_slot('placed', 'pgoutput')");
    db.exec("CREATE PUBLICATION placed FOR TABLE placed");
    db.exec("SELECT pg_create_logical_replication_slot('placed', 'pgoutput')");
    for (const s of [db, other]) {
      s.exec("CREATE ROLE reader LOGIN REPLICATION");
      s.exec("GRANT SELECT ON placed TO reader");
    }
    const front = await freePort();
    // The address leads to the other server for a moment, when the rows are read. Before that are eight
    // queries, for the kind of table, the publication and the slot.
    let queries = 0;
    const link = await openLink(
      front,
      (first) => (first?.includes("replication") || ++queries <= 8 ? db.port : other.port),
      true,
    );
    const dir = served("placed", "placed");
    const url = `postgres://reader@127.0.0.1:${front}/postgres?sslmode=disable`;
    let p = start("talonsearch", ["serve"], dir, url);
    try {
      await until(p.log, async () => /following changes|another server/.test(p.log()));
      expect(queries).toBeGreaterThan(8);
      link.to = () => db.port;
      await p.stop();
      p = start("talonsearch", ["serve"], dir, url);
      await p.says("following changes");
      expect(titles(dir, "placed")).toEqual(["Right"]);
    } finally {
      await p.stop();
      link.close();
    }
  }, 30_000);

  test("a file of someone else is neither overwritten nor deleted", async () => {
    db.exec("CREATE TABLE mine (id int PRIMARY KEY, title text)");
    db.exec("INSERT INTO mine VALUES (1, 'Row')");
    const dir = served("mine", "mine");
    const env = { DATABASE_URL: db.url };
    expect(run(dir, ["sync"], env).code).toBe(0);
    expect(run(dir, ["backup", "saved"]).code).toBe(0);
    const file = path.join(dir, "talonsearch-data/.mine.fill");
    fs.writeFileSync(file, "mine");
    expect(run(dir, ["restore", "mine", "saved", "--force"]).code).toBe(0);
    expect(fs.readFileSync(file, "utf8")).toBe("mine");
    const refused = start("talonsearch", ["serve"], dir, db.url);
    await refused.says(".mine.fill is needed for index `mine`");
    await until("the end", async () => refused.process.exitCode !== null);
    expect(fs.readFileSync(file, "utf8")).toBe("mine");
    fs.rmSync(file);
    const p = start("talonsearch", ["serve"], dir, db.url);
    await p.says("following changes");
    await p.stop();
  }, 30_000);

  test("a row that only sync read does not outlive a failover that loses it", async () => {
    const a = await server(
      "a",
      "hot_standby_feedback=on\nwal_keep_size=64MB\nsync_replication_slots=on\n",
    );
    a.exec("CREATE TABLE t (id int PRIMARY KEY, title text)");
    a.exec("INSERT INTO t VALUES (1, 'First')");
    const front = await freePort();
    let target = a.port;
    const link = await openLink(front, () => target);
    const url = `postgres://app@127.0.0.1:${front}/postgres?sslmode=disable`;
    const b = path.join(tmpDir, "gaps-b");
    const portB = await freePort();
    pgRun("pg_basebackup", [
      "-D",
      b,
      "-d",
      `host=127.0.0.1 port=${a.port} user=app dbname=postgres`,
      "-R",
      "-C",
      "-S",
      "standby",
      "-c",
      "fast",
    ]);
    fs.appendFileSync(path.join(b, "postgresql.conf"), `port=${portB}\n`);
    started.push(b);
    pgCtl(b, "start");
    const onB = (sql: string) =>
      pgRun("psql", [`postgres://app@127.0.0.1:${portB}/postgres`, "-qAtc", sql]);
    const dir = served("t", "t");
    let p = start("talonsearch", ["serve"], dir, url);
    try {
      await p.says("following changes");
      a.exec("INSERT INTO t VALUES (2, 'Second')");
      await until(p.log, async () => titles(dir, "t").length === 2);
      await until("the slot", async () => {
        a.exec("SELECT pg_log_standby_snapshot()");
        onB("SELECT pg_reload_conf()");
        return (
          onB("SELECT count(*) FROM pg_replication_slots WHERE synced AND NOT temporary") === "1"
        );
      });
      await p.stop();
      pgCtl(b, "-m", "fast", "stop");
      a.exec("INSERT INTO t VALUES (3, 'Phantom')");
      const sync = start("talonsearch", ["sync"], dir, url);
      await sync.says('"written": 1');
      pgCtl(a.dir, "-m", "immediate", "stop");
      pgCtl(b, "start");
      pgCtl(b, "promote");
      target = portB;
      p = start("talonsearch", ["serve"], dir, url);
      await p.says("following changes");
      onB("INSERT INTO t VALUES (4, 'Fourth')");
      await until(p.log, async () => titles(dir, "t").includes("Fourth"));
      expect(titles(dir, "t")).toEqual(["First", "Fourth", "Second"]);
    } finally {
      await p.stop();
      link.close();
    }
  }, 60_000);

  test("a table that is replaced while it is followed is read again", async () => {
    const make = (table: string, rows: string): void => {
      db.exec(`CREATE TABLE ${table} (id int PRIMARY KEY, title text)`);
      db.exec(`INSERT INTO ${table} VALUES ${rows}`);
    };
    make("shared", "(1, 'Gone')");
    // Two search servers with a slot each share the publication.
    const [one, two] = ["shared_one", "shared_two"].map((slot) =>
      project(`gaps-${slot}`, {
        ...{ http: "none", http_unix: "s.sock" },
        indexes: {
          shared: {
            source: { url: "$DATABASE_URL", table: "shared", slot, publication: "shared" },
          },
        },
      }),
    ) as [string, string];
    let first = start("talonsearch", ["serve"], one, db.url);
    let second = start("talonsearch", ["serve"], two, db.url);
    const both = (...wanted: string[]): Promise<unknown> =>
      Promise.all(
        [one, two].map((dir) =>
          until(
            () => `${wanted.join()}, not ${titles(dir, "shared").join()}: ${second.log()}`,
            async () => titles(dir, "shared").join() === wanted.join(),
          ),
        ),
      );
    try {
      await first.says("following changes");
      await second.says("following changes");
      // The new table is not published until a server starts, so no change of these is sent.
      db.exec("DROP TABLE shared");
      make("shared", "(2, 'New')");
      await first.stop();
      first = start("talonsearch", ["serve"], one, db.url);
      await first.says("following changes");
      db.exec("INSERT INTO shared VALUES (3, 'Later')");
      await both("Later", "New");

      // Until the read table is noted, a stop would only make it read once more.
      const file = path.join(two, "talonsearch-data/.shared.fill");
      const isNoted = async (): Promise<boolean> =>
        /^[0-9a-f]{16} [0-9a-f]{16} [0-9]+$/.test(fs.readFileSync(file, "utf8"));
      await until("the position", isNoted);

      // Swapped, with rows that were never sent under this name. The last change of the old table comes
      // after the new one has been read by the server that was away, which must not take it.
      await second.stop();
      db.exec("INSERT INTO shared VALUES (4, 'Old')");
      make("shared_new", "(5, 'Swapped')");
      db.exec("ALTER TABLE shared RENAME TO shared_old");
      db.exec("ALTER TABLE shared_new RENAME TO shared");
      db.exec("ALTER PUBLICATION shared ADD TABLE shared");
      db.exec("INSERT INTO shared VALUES (6, 'Then')");
      second = start("talonsearch", ["serve"], two, db.url);
      await both("Swapped", "Then");
      db.exec("INSERT INTO shared VALUES (7, 'Yet more')");
      await both("Swapped", "Then", "Yet more");
      await until("the position", isNoted);

      // A file from before the ID was saved goes on without reading the table.
      await second.stop();
      fs.writeFileSync(file, fs.readFileSync(file, "utf8").slice(0, 33));
      second = start("talonsearch", ["serve"], two, db.url);
      await second.says("following changes");
      expect(second.log()).not.toContain("filled from");
      expect(await isNoted()).toBe(true);
    } finally {
      await first.stop();
      await second.stop();
    }
  }, 60_000);

  test("a missing right is named, with the statement that gives it", async () => {
    db.exec("CREATE DATABASE strict");
    const url = db.url.replace(/postgres$/, "strict");
    const exec = (sql: string) => pgRun("psql", [url, "-qAtv", "ON_ERROR_STOP=1", "-c", sql]);
    exec("CREATE TABLE guarded (id int PRIMARY KEY, title text)");
    exec("INSERT INTO guarded VALUES (1, 'Row')");
    exec('CREATE ROLE "search-reader" LOGIN REPLICATION');
    exec('GRANT SELECT ON guarded TO "search-reader"');
    exec("CREATE PUBLICATION guarded FOR TABLE guarded");
    exec("REVOKE EXECUTE ON FUNCTION pg_control_system() FROM PUBLIC");
    exec("REVOKE EXECUTE ON FUNCTION pg_walfile_name(pg_lsn) FROM PUBLIC");
    const dir = served("guarded", "guarded");
    const reader = url.replace("//app", "//search-reader");
    let p = start("talonsearch", ["serve"], dir, reader);
    try {
      for (const name of ["pg_control_system", "pg_walfile_name"]) {
        await until(p.log, async () => p.process.exitCode !== null);
        const [grant] = /GRANT EXECUTE ON FUNCTION .* TO "search-reader"/.exec(p.log()) ?? [];
        expect(grant).toContain(name);
        exec(grant ?? "");
        p = start("talonsearch", ["serve"], dir, reader);
      }
      await p.says("following changes");
      expect(titles(dir, "guarded")).toEqual(["Row"]);
    } finally {
      await p.stop();
    }
  }, 30_000);

  test("the program on its own stops when a table is replaced before its first change", async () => {
    db.exec("CREATE PUBLICATION alone");
    db.exec("CREATE TABLE marker (id int PRIMARY KEY, title text)");
    const replaced = "public.alone was dropped and made again, or replaced";
    const replace = (): void => {
      db.exec("DROP TABLE IF EXISTS alone_old");
      db.exec("ALTER TABLE alone RENAME TO alone_old");
      db.exec("CREATE TABLE alone (id int PRIMARY KEY, title text)");
      db.exec("INSERT INTO alone VALUES (10, 'Never sent')");
      db.exec("ALTER PUBLICATION alone ADD TABLE alone");
    };
    const mapped = (name: string): string => {
      const dir = project(`gaps-alone-${name}`);
      const mapping = ["alone", "marker"].map((table) => ({
        ...{ schema: "public", table, id_col: "id", title_col: "title", index_dir: table },
      }));
      fs.writeFileSync(path.join(dir, "mapping.json"), JSON.stringify(mapping));
      return dir;
    };
    const follow = async (dir: string, slot: string, ...more: string[]) => {
      const p = start(
        "talonsearch-pg-cdc",
        [
          ...["--url", db.url, "--slot", slot, "--publication", "alone", "--print-ready"],
          ...["--mapping", "mapping.json", "--index-dir", "data", ...more],
        ],
        dir,
      );
      await until(p.log, async () => /READY|must be read again/.test(p.log()));
      return p;
    };
    const stopsBecauseReplaced = async (p: Awaited<ReturnType<typeof follow>>): Promise<void> => {
      await p.says(replaced);
      await until("the end", async () => p.process.exitCode !== null);
      expect(p.process.exitCode).not.toBe(0);
    };
    db.exec("CREATE TABLE alone (id int PRIMARY KEY, title text)");
    db.exec("INSERT INTO alone VALUES (1, 'Copied')");
    db.exec("ALTER PUBLICATION alone ADD TABLE alone, marker");

    // After a first copy.
    let p = await follow(mapped("copy"), "alone_copy", "--create-slot", "--backfill");
    replace();
    db.exec("INSERT INTO alone VALUES (11, 'Later')");
    await stopsBecauseReplaced(p);

    // After a start from a saved position.
    const dir = mapped("saved");
    p = await follow(dir, "alone_saved", "--create-slot", "--backfill");
    const changed = async (id: number): Promise<void> => {
      db.exec(`INSERT INTO marker VALUES (${id}, 'Saved')`);
      const index = path.join(dir, "data/marker");
      await until(p.log, async () => String(id) in documents(index));
    };
    await changed(1);
    await p.stop();
    p = await follow(dir, "alone_saved");
    replace();
    db.exec("INSERT INTO alone VALUES (12, 'Later')");
    await stopsBecauseReplaced(p);

    // Replaced while the program was off, with a change of the former table still to come: the index has
    // the rows of that one.
    const off = mapped("off");
    p = await follow(off, "alone_off", "--create-slot", "--backfill");
    await p.stop();
    db.exec("INSERT INTO alone VALUES (13, 'Of the former table')");
    replace();
    p = await follow(off, "alone_off");
    await stopsBecauseReplaced(p);
  }, 60_000);

  test("misses nothing when its slot is moved while a later table is still read", async () => {
    const own = await server("moved-slot");
    own.exec("CREATE TABLE early (id int PRIMARY KEY, title text)");
    own.exec("CREATE TABLE late (id int PRIMARY KEY, title text)");
    own.exec("INSERT INTO early VALUES (1, 'before'); INSERT INTO late VALUES (1, 'row')");
    const source = { url: "$DATABASE_URL", slot: "moved", publication: "moved" };
    const slow = "SELECT late.id, late.title FROM late CROSS JOIN pg_sleep(3)";
    const dir = project("gaps-moved-slot", {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: {
        a_early: { source: { ...source, table: "early" } },
        b_late: { source: { ...source, query: slow, follow: { late: "id" } } },
      },
    });
    const p = start("talonsearch", ["serve"], dir, own.url);
    try {
      await p.says("`a_early` filled from");
      own.exec("UPDATE early SET title = 'after' WHERE id = 1");
      own.exec("SELECT pg_replication_slot_advance('moved', pg_current_wal_insert_lsn())");
      expect(p.log()).not.toContain("`b_late` filled from");
      await p.says("following changes");
      await until(
        () => `${titles(dir, "a_early").join()}: ${p.log()}`,
        async () => titles(dir, "a_early").join() === "after",
      );
    } finally {
      await p.stop();
    }
  }, 60_000);

  test("ends when the server has no TLS and the address asks for it", async () => {
    const own = await server("plain");
    own.exec("CREATE TABLE plain (id int PRIMARY KEY, title text)");
    const dir = served("plain", "plain");
    let p = start("talonsearch", ["serve"], dir, own.url);
    try {
      await p.says("following changes");
      await p.stop();
      // Also when it has a copy that it could go on answering from.
      p = start("talonsearch", ["serve"], dir, `${own.url}?sslmode=require`);
      await until(p.log, async () => p.process.exitCode !== null);
      expect(p.process.exitCode).toBe(1);
      expect(p.log()).toContain("the server has no TLS, which `sslmode` asks for");
      expect(p.log()).not.toContain("lost the database");
    } finally {
      await p.stop();
    }
  }, 60_000);

  test("signs in with a password", async () => {
    const own = await server("password");
    own.exec("CREATE TABLE secret (id int PRIMARY KEY, title text)");
    own.exec("INSERT INTO secret VALUES (1, 'Row')");
    own.exec("ALTER ROLE app PASSWORD 'p w/ä'");
    fs.writeFileSync(
      path.join(own.dir, "pg_hba.conf"),
      "host all,replication all all scram-sha-256",
    );
    pgCtl(own.dir, "reload");
    const as = (password: string): string =>
      own.url.replace("app@", `app:${encodeURIComponent(password)}@`);
    const dir = served("password", "secret");
    const wrong = start("talonsearch", ["serve"], dir, as("other"));
    await wrong.says("password authentication failed");
    await wrong.stop();
    const p = start("talonsearch", ["serve"], dir, as("p w/ä"));
    try {
      await p.says("following changes");
      expect(titles(dir, "secret")).toEqual(["Row"]);
    } finally {
      await p.stop();
    }
  }, 30_000);
});
