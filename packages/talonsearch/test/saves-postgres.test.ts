// The follower of PostgreSQL saves its position less often than changes come. Whatever ends it meanwhile,
// the index ends as the table is.
import { afterAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, until } from "./cli.ts";
import { documents, openLink, start } from "./link.ts";
import { kill, primary, rowsIn, rowsOf, served, standby, stopServers, storm } from "./cluster.ts";
import { PG_BIN, pgCtl } from "./postgres.ts";

describe.skipIf(!PG_BIN)("PostgreSQL, saves of the position", () => {
  afterAll(stopServers);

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
