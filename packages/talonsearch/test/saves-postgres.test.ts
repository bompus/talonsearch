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
});
