// The follower of PostgreSQL saves its position less often than changes come. Whatever ends it meanwhile,
// the index ends as the table is.
import { afterAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, tmpDir, until } from "./cli.ts";
import { documents, openLink, start } from "./link.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

describe.skipIf(!PG_BIN)("PostgreSQL, saves of the position", () => {
  const started: string[] = [];
  afterAll(() => started.forEach((dir) => pgCtl(dir, "-m", "immediate", "stop")));
  const server = async (dir: string, port: number) => {
    started.push(dir);
    pgCtl(dir, "start");
    const url = `postgres://app@127.0.0.1:${port}/postgres`;
    return {
      ...{ dir, port, url },
      exec: (sql: string) => pgRun("psql", [url, "-qAtv", "ON_ERROR_STOP=1", "-c", sql]),
    };
  };
  const primary = async (name: string) => {
    const dir = path.join(tmpDir, `saves-${name}`);
    const port = await freePort();
    pgInit(dir, port, "hot_standby_feedback=on\nwal_keep_size=256MB\nsync_replication_slots=on\n");
    const a = await server(dir, port);
    a.exec("CREATE TABLE t (id int PRIMARY KEY, title text); CREATE TABLE other (n int)");
    a.exec("INSERT INTO t VALUES (0, 'first'); INSERT INTO other VALUES (0)");
    return a;
  };
  type Server = Awaited<ReturnType<typeof server>>;
  /** Adds a standby, which has the slot of `serve` once that follows. */
  const standby = async (a: Server) => {
    const dir = `${a.dir}-standby`;
    const port = await freePort();
    const from = `host=127.0.0.1 port=${a.port} user=app dbname=postgres`;
    pgRun("pg_basebackup", ["-D", dir, "-d", from, "-R", "-C", "-S", "standby", "-c", "fast"]);
    fs.appendFileSync(path.join(dir, "postgresql.conf"), `port=${port}\n`);
    const b = await server(dir, port);
    const hasSlot = async (): Promise<boolean> => {
      a.exec("SELECT pg_log_standby_snapshot()");
      b.exec("SELECT pg_reload_conf()");
      const slots = "SELECT count(*) FROM pg_replication_slots WHERE synced AND NOT temporary";
      return b.exec(slots) === "1";
    };
    return { ...b, hasSlot };
  };
  const served = (name: string): string =>
    project(`saves-${name}`, {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: { t: { source: { url: "$DATABASE_URL", table: "t" } } },
    });
  const rowsOf = (db: Server) =>
    Object.fromEntries(
      db
        .exec("SELECT id || ' ' || title FROM t ORDER BY id")
        .split("\n")
        .filter(Boolean)
        .map((line) => line.split(" ")),
    );
  const rowsIn = (dir: string) =>
    Object.fromEntries(
      Object.entries(documents(path.join(dir, "talonsearch-data/t"))).map(([id, d]) => [
        id,
        d["title"],
      ]),
    );
  /** Changes rows until `end` is called: single ones, 200 at once, and another table. */
  const storm = (db: Server) => {
    const sql = new Bun.SQL(db.url, { max: 3 });
    let isOver = false;
    let n = 0;
    const write = async (): Promise<void> => {
      while (!isOver) {
        // Less than the follower can do on a busy machine.
        await Bun.sleep(4);
        const id = 1 + Math.floor(Math.random() * 300);
        const kind = ++n % 10;
        const put = `ON CONFLICT (id) DO UPDATE SET title = EXCLUDED.title`;
        await sql.unsafe(
          kind === 0
            ? `INSERT INTO t SELECT g, 'v${n}' FROM generate_series(${id}, ${id + 199}) g ORDER BY g ${put}`
            : kind < 3
              ? `DELETE FROM t WHERE id = ${id}`
              : kind < 5
                ? "UPDATE other SET n = n + 1"
                : `INSERT INTO t VALUES (${id}, 'v${n}') ${put}`,
        );
      }
    };
    // Two transactions may lock the same rows in another order, or lose their server.
    const again = async (): Promise<void> => {
      while (!isOver) {
        await write().catch(() => Bun.sleep(5));
      }
    };
    const writers = [again(), again(), again()];
    return async () => {
      isOver = true;
      await Promise.all(writers);
      await sql.close({ timeout: 0 });
    };
  };
  const kill = async (p: ReturnType<typeof start>): Promise<void> => {
    p.process.kill("SIGKILL");
    await until("the end", async () => (p.process.exitCode ?? p.process.signalCode) !== null);
  };

  test.concurrent("killed again and again while rows change", async () => {
    const db = await primary("kill");
    const dir = served("kill");
    let p = start("talonsearch", ["serve"], dir, db.url);
    const end = await p.says("following changes").then(() => storm(db));
    try {
      for (let i = 0; i < 8; i++) {
        await Bun.sleep(150 + Math.random() * 300);
        await kill(p);
        p = start("talonsearch", ["serve"], dir, db.url);
        await p.says("following changes");
        expect(p.log()).not.toContain("filled from");
      }
      await end();
      db.exec("INSERT INTO t VALUES (1000, 'last')");
      await until(p.log, async () => "1000" in rowsIn(dir));
      expect(rowsIn(dir)).toEqual(rowsOf(db));
    } finally {
      await end();
      await p.stop();
    }
  }, 90_000);

  for (const isSaved of [false, true]) {
    test.concurrent(`a failover loses changes ${isSaved ? "while they come" : "whose position was not saved"}`, async () => {
      const name = isSaved ? "storm" : "unsaved";
      const a = await primary(name);
      const b = await standby(a);
      const front = await freePort();
      let target = a.port;
      const link = await openLink(front, () => target);
      const url = `postgres://app@127.0.0.1:${front}/postgres?sslmode=disable`;
      const dir = served(name);
      const data = path.join(dir, "talonsearch-data");
      let p = start("talonsearch", ["serve"], dir, url);
      let end = async (): Promise<void> => {};
      try {
        await p.says("following changes");
        a.exec("INSERT INTO t VALUES (1, 'second')");
        await until(p.log, async () => "1" in rowsIn(dir));
        await until("the slot", b.hasSlot, 60);
        pgCtl(b.dir, "-m", "fast", "stop");
        if (isSaved) {
          end = storm(a);
          await Bun.sleep(1000 + Math.random() * 300);
        } else {
          // The disk takes the change, and nothing of the position after it. Once more if something
          // else had a position saved first, which ends the program too.
          const file = fs.readdirSync(data).find((f) => f.endsWith(".checkpoint")) ?? "";
          const blocked = path.join(data, `${file}.tmp`);
          for (let id = 2, isIn = false; !isIn; id++) {
            // While the program saves, there is a file of that name.
            await until("a moment without a save", async () => {
              fs.mkdirSync(blocked);
              return true;
            });
            a.exec(`INSERT INTO t VALUES (${id}, 'phantom')`);
            const has = async () => String(id) in rowsIn(dir);
            await until(p.log, async () => (await has()) || p.process.exitCode !== null);
            await kill(p);
            isIn = await has();
            fs.rmdirSync(blocked);
            if (!isIn) {
              p = start("talonsearch", ["serve"], dir, url);
              await p.says("following changes");
            }
          }
        }
        await kill(p);
        pgCtl(a.dir, "-m", "immediate", "stop");
        await end();
        pgCtl(b.dir, "start");
        pgCtl(b.dir, "promote");
        target = b.port;
        // New changes take the positions of the lost ones.
        b.exec("INSERT INTO t SELECT g, 'new' FROM generate_series(5000, 5100) g");
        p = start("talonsearch", ["serve"], dir, url);
        await p.says("following changes");
        expect(p.log()).toContain("lost changes this index already had");
        b.exec("INSERT INTO t VALUES (6000, 'last')");
        await until(p.log, async () => "6000" in rowsIn(dir));
        expect(rowsIn(dir)).toEqual(rowsOf(b));
      } finally {
        await end();
        await p.stop();
        link.close();
      }
    }, 120_000);
  }

  test.concurrent("a failover that loses only changes of other tables reads nothing again", async () => {
    const a = await primary("others");
    const b = await standby(a);
    const front = await freePort();
    let target = a.port;
    const link = await openLink(front, () => target);
    const url = `postgres://app@127.0.0.1:${front}/postgres?sslmode=disable`;
    const dir = served("others");
    const data = path.join(dir, "talonsearch-data");
    let p = start("talonsearch", ["serve"], dir, url);
    try {
      await p.says("following changes");
      a.exec("INSERT INTO t VALUES (1, 'second')");
      await until(p.log, async () => "1" in rowsIn(dir));
      await until("the slot", b.hasSlot, 60);
      pgCtl(b.dir, "-m", "fast", "stop");
      a.exec("INSERT INTO other SELECT g FROM generate_series(1, 1000) g");
      const at = a.exec("SELECT pg_current_wal_lsn()");
      const file = fs.readdirSync(data).find((f) => f.endsWith(".checkpoint")) ?? "";
      const saved = (): string => fs.readFileSync(path.join(data, file), "utf8");
      const isPast = async () =>
        a.exec(`SELECT '${saved()}'::pg_lsn > '${at}'::pg_lsn - 500`) === "t";
      await until("the position", isPast);
      pgCtl(a.dir, "-m", "immediate", "stop");
      // The connection ends, and the limit is that of the indexes.
      await p.says("lost the database");
      await kill(p);
      pgCtl(b.dir, "start");
      pgCtl(b.dir, "promote");
      target = b.port;
      // These take the positions of the lost ones.
      b.exec("INSERT INTO t SELECT g, 'new' FROM generate_series(5000, 5100) g");
      p = start("talonsearch", ["serve"], dir, url);
      await p.says("following changes");
      await until(p.log, async () => "5100" in rowsIn(dir));
      expect(rowsIn(dir)).toEqual(rowsOf(b));
      expect(p.log()).not.toContain("again");
      expect(p.log()).not.toContain("filled from");
    } finally {
      await p.stop();
      link.close();
    }
  }, 120_000);

  test.concurrent("reading, saving, telling the server and settling do not wait for each other", async () => {
    const db = await primary("four");
    db.exec("CREATE TABLE names (id int PRIMARY KEY, t_id int, name text)");
    db.exec("ALTER TABLE names REPLICA IDENTITY FULL");
    const url = "$DATABASE_URL";
    const query =
      "SELECT t.id, t.title, (SELECT string_agg(n.name, ' ') FROM names n WHERE n.t_id = t.id) AS body FROM t";
    const dir = project("saves-four", {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: {
        t: { source: { url, table: "t" } },
        q: { source: { url, query, follow: { t: "id", names: "t_id" } } },
      },
    });
    const data = path.join(dir, "talonsearch-data");
    const p = start("talonsearch", ["serve"], dir, db.url);
    const sql = new Bun.SQL(db.url, { max: 5 });
    const within = async (what: string, seconds: number, is: () => Promise<boolean>) => {
      const began = performance.now();
      await until(() => `${what}: ${p.log()}`, is, 40);
      const took = (performance.now() - began) / 1000;
      expect(`${what} ${took < seconds ? "in time" : `after ${took.toFixed(1)} s`}`).toBe(
        `${what} in time`,
      );
    };
    const isPast = async (lsn: string, at: string): Promise<boolean> =>
      (await sql.unsafe(`SELECT '${lsn}'::pg_lsn >= '${at}'::pg_lsn AS past`))[0].past;
    try {
      await p.says("following changes");
      const files = fs.readdirSync(data);
      const file = (end: string): string =>
        fs.readFileSync(path.join(data, files.find((f) => f.endsWith(end)) ?? ""), "utf8");
      for (const [round, commits, hasTraffic] of [
        [1, 1, false],
        [2, 200, false],
        [3, 200, true],
      ] as const) {
        let isOver = !hasTraffic;
        const traffic = (async (): Promise<void> => {
          while (!isOver) {
            await sql.unsafe("UPDATE other SET n = n + 1");
            await Bun.sleep(10);
          }
        })();
        try {
          const ids = Array.from({ length: commits }, (_, i) => round * 1000 + i);
          await Promise.all(
            ids.map((id) =>
              sql.begin(async (tx) => {
                await tx.unsafe(`INSERT INTO t VALUES (${id}, 'title')`);
                await tx.unsafe(`INSERT INTO names VALUES (${id}, ${id}, 'name${round}')`);
              }),
            ),
          );
          const [{ at }] = await sql.unsafe("SELECT pg_current_wal_insert_lsn()::text AS at");
          const last = String(ids.at(-1));
          await within(`${round}: the row`, 3, async () => last in rowsIn(dir));
          await within(`${round}: the document`, 3, async () => {
            const docs = documents(path.join(data, "q"));
            return ids.every((id) => docs[String(id)]?.["body"] === `name${round}`);
          });
          // The next keepalive of the server names a position past the commit only when something else
          // is written, so what counts is that of the last commit.
          const slot = "SELECT confirmed_flush_lsn::text AS at FROM pg_replication_slots";
          const near = `SELECT ('${at}'::pg_lsn - 300)::text AS at`;
          const [{ at: commit }] = await sql.unsafe(near);
          await within(`${round}: the position`, 2, async () =>
            isPast(file(".checkpoint"), commit),
          );
          await within(`${round}: the report`, 3, async () =>
            isPast((await sql.unsafe(slot))[0].at, commit),
          );
          await within(`${round}: the limit`, 9, async () => {
            const [{ now }] = await sql.unsafe("SELECT pg_current_wal_insert_lsn()::text AS now");
            const limit = Number(file(".server").split(" ")[2]);
            const [{ n }] = await sql.unsafe(`SELECT ('${now}'::pg_lsn - '0/0')::text AS n`);
            return limit <= Number(n);
          });
        } finally {
          isOver = true;
          await traffic;
        }
      }
    } finally {
      await p.stop();
      await sql.close({ timeout: 0 });
    }
  }, 150_000);
});
