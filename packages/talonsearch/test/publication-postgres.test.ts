// What `serve` does when a publication of PostgreSQL is not as it should be, however that came about: it
// may miss changes for a while, and must never keep a wrong index after that.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, run, tmpDir, until } from "./cli.ts";
import { documents, start, type Program } from "./link.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

describe.skipIf(!PG_BIN).each([
  ["on the primary", false],
  ["through a standby", true],
])("PostgreSQL, a publication that is changed, %s", (_, isStandby) => {
  const place = isStandby ? "standby" : "primary";
  const server = path.join(tmpDir, `publication-db-${place}`);
  let standby = "";
  let url = "";
  let sql: InstanceType<typeof Bun.SQL>;
  beforeAll(async () => {
    const port = await freePort();
    pgInit(server, port, "max_replication_slots=20\nmax_wal_senders=20\nwal_keep_size=256MB\n");
    pgCtl(server, "start");
    url = `postgres://app@127.0.0.1:${port}/postgres`;
    sql = new Bun.SQL(url, { max: 4 });
    if (isStandby) {
      const second = await freePort();
      standby = `${server}-2`;
      const from = `host=127.0.0.1 port=${port} user=app dbname=postgres`;
      pgRun("pg_basebackup", ["-D", standby, "-d", from, "-R", "-C", "-S", "second", "-c", "fast"]);
      const settings = `port=${second}\nhot_standby_feedback=on\n`;
      fs.appendFileSync(path.join(standby, "postgresql.conf"), settings);
      pgCtl(standby, "start");
      url = `postgres://app@127.0.0.1:${port},127.0.0.1:${second}/postgres?target_session_attrs=prefer-standby`;
    }
  }, 60_000);
  afterAll(async () => {
    await sql.close();
    for (const dir of [standby, server].filter(Boolean)) {
      pgCtl(dir, "-m", "immediate", "stop");
    }
  });

  /** In one transaction, as PostgreSQL takes several statements that come together. */
  const exec = (text: string) => sql.unsafe(text).simple();
  /** A group with two partitioned tables and a plain one, each in an index of its own. */
  const group = async (name: string) => {
    const tables = ["a", "b", "plain"].map((t) => `${name}_${t}`);
    const [a, b, plain] = tables as [string, string, string];
    for (const t of [a, b]) {
      await exec(`CREATE TABLE ${t} (id int PRIMARY KEY, title text) PARTITION BY RANGE (id);
        CREATE TABLE ${t}_1 PARTITION OF ${t} FOR VALUES FROM (0) TO (50);
        CREATE TABLE ${t}_2 PARTITION OF ${t} FOR VALUES FROM (50) TO (1000)`);
    }
    await exec(`CREATE TABLE ${plain} (id int PRIMARY KEY, title text);
      INSERT INTO ${a} VALUES (1, 'one'); INSERT INTO ${b} VALUES (1, 'one'); INSERT INTO ${plain} VALUES (1, 'one')`);
    const source = { url: "$DATABASE_URL", slot: name, publication: name };
    const dir = project(`publication-${place}-${name}`, {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: Object.fromEntries(tables.map((t) => [t, { source: { ...source, table: t } }])),
    });
    const indexed = (t: string): Record<string, unknown> =>
      Object.fromEntries(
        Object.entries(documents(path.join(dir, "talonsearch-data", t))).map(([id, d]) => [
          id,
          d["title"],
        ]),
      );
    const wanted = async (t: string): Promise<Record<string, unknown>> => {
      const rows: { id: number; title: string }[] = await sql.unsafe(`SELECT id, title FROM ${t}`);
      return Object.fromEntries(rows.map((r) => [String(r.id), r.title]));
    };
    let mark = 100;
    return {
      ...{ a, b, plain, dir, tables, indexed },
      start: () => start("talonsearch", ["serve"], dir, url),
      asWhole: (on: boolean) =>
        exec(`ALTER PUBLICATION ${name} SET (publish_via_partition_root = ${on})`),
      publish: (kinds: string) => exec(`ALTER PUBLICATION ${name} SET (publish = '${kinds}')`),
      /** Waits until all from before has come, and compares. */
      async isRight(p: Program): Promise<void> {
        mark += 1;
        await sql.begin(async (tx) => {
          for (const t of tables) {
            await tx.unsafe(`INSERT INTO ${t} VALUES (${mark}, 'mark')`);
          }
        });
        for (const t of tables) {
          const has = async () => String(mark) in indexed(t);
          await until(() => `${mark} in ${t}: ${p.log()}`, has, 40);
          expect(indexed(t), `${t}: ${p.log()}`).toEqual(await wanted(t));
        }
      },
    };
  };
  const ended = (p: Program) => until(p.log, async () => p.process.exitCode !== null, 90);
  const all = "insert, update, delete, truncate";

  test.concurrent("older changes are not put over what was read again", async () => {
    const g = await group("older");
    let p = g.start();
    try {
      await p.says("following changes");
      await p.stop();
      // One that is sent under the right name, and its end under another one.
      await exec(`INSERT INTO ${g.a} VALUES (2, 'gone')`);
      await g.asWhole(false);
      await exec(`DELETE FROM ${g.a} WHERE id = 2`);
      p = g.start();
      await ended(p);
      expect(p.log()).toContain("publish_via_partition_root = true");
      await g.asWhole(true);
      p = g.start();
      await p.says("following changes");
      await g.isRight(p);
      await p.stop();
      p = g.start();
      await p.says("following changes");
      await g.isRight(p);
      expect(p.log()).not.toContain("filled from");
    } finally {
      await p.stop();
    }
  }, 60_000);

  test.concurrent("a transaction with two tables under other names is read again once", async () => {
    const g = await group("twice");
    let p = g.start();
    try {
      await p.says("following changes");
      await p.stop();
      await g.asWhole(false);
      await exec(`UPDATE ${g.a} SET title = 'both'; UPDATE ${g.b} SET title = 'both'`);
      await g.asWhole(true);
      p = g.start();
      await until(p.log, async () => g.indexed(g.b)["1"] === "both", 40);
      await g.isRight(p);
      expect(p.log().split("must be read again").length - 1).toBe(1);
    } finally {
      await p.stop();
    }
  }, 60_000);

  test.concurrent("one that leaves out deletes is noticed within a minute", async () => {
    const g = await group("minute");
    let p = g.start();
    try {
      await p.says("following changes");
      await g.isRight(p);
      await g.publish("insert, update");
      await exec(`DELETE FROM ${g.plain} WHERE id = 1; INSERT INTO ${g.plain} VALUES (3, 'on')`);
      await until(p.log, async () => "3" in g.indexed(g.plain));
      expect("1" in g.indexed(g.plain)).toBe(true);
      await ended(p);
      expect(p.log()).toContain("leaves out some kinds of changes");
      await g.publish(all);
      p = g.start();
      await p.says("following changes");
      await g.isRight(p);
    } finally {
      await p.stop();
    }
  }, 120_000);

  test.concurrent("what `check` says is all there is to do", async () => {
    const g = await group("advice");
    let p = g.start();
    const env = { DATABASE_URL: url };
    const advice = (): string => run(g.dir, ["check"], env).json.indexes[2].error;
    try {
      await p.says("following changes");
      for (const [wrong, words] of [
        [() => g.publish("insert, update"), "leaves out some kinds"],
        [
          () =>
            exec(`ALTER PUBLICATION advice SET TABLE ${g.a}, ${g.b}, ${g.plain} WHERE (id > 5)`),
          "has only some rows",
        ],
      ] as const) {
        await wrong();
        await exec(`DELETE FROM ${g.plain} WHERE id = 1; INSERT INTO ${g.plain} VALUES (7, 'on')`);
        await until(p.log, async () => "7" in g.indexed(g.plain));
        await p.stop();
        expect(advice()).toContain(words);
        expect(advice()).toContain("run `talonsearch sync` after that and before");
        await g.publish(all);
        await exec(`ALTER PUBLICATION advice SET TABLE ${g.a}, ${g.b}, ${g.plain}`);
        expect(run(g.dir, ["sync"], env).code).toBe(0);
        p = g.start();
        await p.says("following changes");
        await g.isRight(p);
        await exec(`DELETE FROM ${g.plain} WHERE id = 7; INSERT INTO ${g.plain} VALUES (1, 'one')`);
      }
    } finally {
      await p.stop();
    }
  }, 90_000);

  test.concurrent("random changes of rows and settings, and restarts, end in a right index", async () => {
    const g = await group("random");
    let seed = 5;
    const below = (n: number): number => {
      seed = (Math.imul(seed, 1_103_515_245) + 12_345) >>> 0;
      return (seed >>> 8) % n;
    };
    const change = (): string => {
      const t = g.tables[below(3)]!;
      const [id, other] = [1 + below(99), 1 + below(99)];
      return [
        `INSERT INTO ${t} VALUES (${id}, 'w${below(1000)}') ON CONFLICT (id) DO UPDATE SET title = EXCLUDED.title`,
        `UPDATE ${t} SET title = 'w${below(1000)}' WHERE id < ${id}`,
        `DELETE FROM ${t} WHERE id = ${id}`,
        `DELETE FROM ${t} WHERE id BETWEEN ${id} AND ${id + 10}`,
        // To another partition, unless there is one.
        `UPDATE ${t} SET id = ${other} WHERE id = ${id} AND NOT EXISTS (SELECT 1 FROM ${t} WHERE id = ${other})`,
      ][below(5)]!;
    };
    const rows = async (n: number): Promise<void> => {
      for (let i = 0; i < n; i++) {
        await exec(Array.from({ length: 1 + below(4) }, change).join("; "));
      }
    };
    let isWhole = true;
    let p = g.start();
    await p.says("following changes");
    const seen = { overs: 0, refused: 0 };
    const again = async (): Promise<void> => {
      seen.overs += p.log().includes("must be read again") ? 1 : 0;
      await p.stop();
      p = g.start();
    };
    try {
      // A slot on a standby takes some seconds.
      const end = Date.now() + (isStandby ? 100_000 : 40_000);
      while (Date.now() < end) {
        await rows(1 + below(5));
        await Bun.sleep(below(200));
        const what = below(isStandby ? 9 : 8);
        if (what < 3) {
          isWhole = !isWhole;
          await g.asWhole(isWhole);
        } else if (what === 3) {
          const gone = new Promise((done) => p.process.once("exit", done));
          if (p.process.kill("SIGKILL")) {
            await gone;
          }
        } else if (what === 4) {
          await p.stop();
        } else if (what === 5) {
          // Left out while nobody looks. Either `serve` finds it so, or somebody knows what to do.
          await p.stop();
          await rows(2);
          await g.publish(["insert, update", "insert", "update, delete, truncate"][below(3)]!);
          await rows(3);
          if (below(2) === 0) {
            await again();
            await ended(p);
            await g.publish(all);
          } else {
            await g.publish(all);
            expect(run(g.dir, ["sync", "--allow-empty"], { DATABASE_URL: url }).code).toBe(0);
          }
        } else if (what === 8) {
          // It goes on at the primary, and gets a slot ready for when this is back.
          pgCtl(standby, "-m", ["fast", "immediate"][below(2)]!, "stop");
          await rows(3);
          await Bun.sleep(below(3000));
          pgCtl(standby, "start");
        }
        if (p.process.exitCode !== null || p.process.signalCode !== null) {
          seen.refused += p.log().includes("Run as its owner") ? 1 : 0;
          await again();
        }
      }
      await g.asWhole(true);
      await until(p.log, async () => p.process.exitCode !== null, 3).catch(() => {});
      if (p.process.exitCode !== null) {
        await again();
      }
      await p.says("following changes");
      await g.isRight(p);
      await again();
      await p.says("following changes");
      await rows(5);
      await g.isRight(p);
      // It went through what it is about.
      expect(seen.overs + seen.refused).toBeGreaterThan(3);
    } finally {
      await p.stop();
    }
  }, 240_000);
});
