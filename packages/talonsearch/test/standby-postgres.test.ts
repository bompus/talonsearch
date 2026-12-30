// Follows a standby of PostgreSQL, whose address may lead to another server later.
import { afterAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, until } from "./cli.ts";
import {
  kill,
  primary,
  rowsIn,
  rowsOf,
  standby,
  stopServers,
  storm,
  type Server,
} from "./cluster.ts";
import { documents, openLink, start, type Program } from "./link.ts";
import { PG_BIN, pgCtl } from "./postgres.ts";

describe.skipIf(!PG_BIN)("PostgreSQL, from a standby", () => {
  afterAll(stopServers);
  const make = async (name: string, settings = "") => {
    const a = await primary(name);
    a.exec("CREATE PUBLICATION talonsearch FOR TABLE t, other");
    const b = await standby(a, "standby", settings);
    // Only follows, so READY means that the index is filled.
    const dir = project(`standby-${name}`, {
      http: "none",
      indexes: { t: { source: { url: "$DATABASE_URL", table: "t" } } },
    });
    return { a, b, dir };
  };
  const serve = (dir: string, url: string): Program =>
    start("talonsearch", ["serve"], dir, url, { TALONSEARCH_PG_LOOK_MS: "500" });
  const times = (p: Program, text: string): number => p.log().split(text).length - 1;
  /** A new slot waits for snapshots, which an idle primary writes seldom. */
  const ready = (p: Program, a?: Server, count = 1) =>
    until(
      p.log,
      async () => {
        a?.exec("SELECT pg_log_standby_snapshot()");
        return times(p, "following changes") === count;
      },
      90,
    );
  /** Until the index has what a last change of `db` brings, and then compares all. */
  const isEqual = async (p: Program, dir: string, db: Server, id: number): Promise<void> => {
    db.exec(`INSERT INTO t VALUES (${id}, 'last')`);
    await until(p.log, async () => String(id) in rowsIn(dir), 40);
    expect(rowsIn(dir)).toEqual(rowsOf(db));
  };
  const slots = (db: Server): string =>
    db.exec(
      "SELECT coalesce(string_agg(slot_name, ' ' ORDER BY slot_name), 'none') FROM pg_replication_slots WHERE slot_type = 'logical' AND NOT (synced AND pg_is_in_recovery())",
    );
  /** Has the file beside the position say that the index may have far more than the standby. */
  const raiseLimit = (dir: string): void => {
    const data = path.join(dir, "talonsearch-data");
    const name = fs.readdirSync(data).find((f) => /^\.pg-.*\.server$/.test(f)) ?? "";
    const [system, timeline, limit] = fs.readFileSync(path.join(data, name), "utf8").split(" ");
    fs.writeFileSync(path.join(data, name), `${system} ${timeline} ${Number(limit) + 1e9}`);
  };

  test.concurrent("follows it through kills, and leaves nothing on the primary", async () => {
    const { a, b, dir } = await make("random");
    let p = serve(dir, b.url);
    const end = storm(a);
    try {
      await ready(p, a);
      expect([slots(a), slots(b)]).toEqual(["none", "talonsearch_postgres_standby"]);
      for (let i = 0; i < 8; i++) {
        await Bun.sleep(100 + Math.random() * 500);
        await kill(p);
        p = serve(dir, b.url);
        await ready(p);
        expect(p.log()).not.toContain("filled from");
      }
      await end();
      await isEqual(p, dir, a, 1000);
    } finally {
      await end();
      await p.stop();
    }
  }, 150_000);

  test.concurrent("goes on when it becomes the primary, or reads all again", async () => {
    const { a, b, dir } = await make("promoted");
    let p = serve(dir, b.url);
    let end = storm(a);
    try {
      await ready(p, a);
      await end();
      await isEqual(p, dir, a, 1000);
      // Nothing changes meanwhile, so nothing is read again. The limit stays ahead for 5 seconds.
      await Bun.sleep(6000);
      await p.stop();
      pgCtl(a.dir, "-m", "fast", "stop");
      pgCtl(b.dir, "promote");
      p = serve(dir, b.url);
      await ready(p);
      expect(p.log()).not.toContain("filled from");
      expect(slots(b)).toBe("talonsearch_postgres_standby");
      end = storm(b);
      await Bun.sleep(1000);
      await end();
      await isEqual(p, dir, b, 1001);
    } finally {
      await end();
      await p.stop();
    }
  }, 150_000);

  test.concurrent("goes on or reads again when it becomes the primary amid changes", async () => {
    const { a, b, dir } = await make("amid");
    const p = serve(dir, b.url);
    let end = storm(a);
    try {
      await ready(p, a);
      pgCtl(a.dir, "-m", "immediate", "stop");
      pgCtl(b.dir, "promote");
      const old = end;
      end = storm(b);
      await old();
      await ready(p, undefined, 2);
      await Bun.sleep(1000);
      await end();
      await isEqual(p, dir, b, 1000);
    } finally {
      await end();
      await p.stop();
    }
  }, 150_000);

  test.concurrent("reads again when the standby had to give up the slot", async () => {
    const settings = "hot_standby_feedback=off\nmax_standby_streaming_delay=0\n";
    const { a, b, dir } = await make("conflict", settings);
    const p = serve(dir, b.url);
    try {
      await ready(p, a);
      for (const sql of ["CREATE TABLE gone (n int)", "DROP TABLE gone", "VACUUM pg_class"]) {
        a.exec(sql);
      }
      await ready(p, a, 2);
      expect(p.log()).toContain("because the replication slot is gone");
      await isEqual(p, dir, a, 1000);
    } finally {
      await p.stop();
    }
  }, 150_000);

  test.concurrent("a primary with a slot of another program under the standby's name", async () => {
    const { a, dir } = await make("foreign");
    a.exec("SELECT pg_create_physical_replication_slot('talonsearch_postgres_standby')");
    const p = serve(dir, a.url);
    try {
      await ready(p);
      expect(slots(a)).toBe("talonsearch_postgres");
      await isEqual(p, dir, a, 1000);
    } finally {
      await p.stop();
    }
  }, 150_000);

  test.concurrent("keeps no change that a standby never got before it took over", async () => {
    const { a, b, dir } = await make("behind");
    let p = serve(dir, b.url);
    try {
      await ready(p, a);
      await p.stop();
      raiseLimit(dir);
      p = serve(dir, b.url);
      await ready(p);
      expect(p.log()).not.toContain("filled from");
      await isEqual(p, dir, a, 1000);
      await p.stop();
      pgCtl(a.dir, "-m", "immediate", "stop");
      pgCtl(b.dir, "promote");
      p = serve(dir, b.url);
      await ready(p);
      expect(p.log()).toContain("the failover lost changes this index already had");
      // A copy on the next standby would have the name of the slot that `serve` makes there.
      const isCopied = "SELECT failover FROM pg_replication_slots WHERE slot_type = 'logical'";
      expect([slots(b), b.exec(isCopied)]).toEqual(["talonsearch_postgres_standby", "f"]);
      await isEqual(p, dir, b, 1001);
    } finally {
      await p.stop();
    }
  }, 150_000);

  test.concurrent("notices that its standby follows another primary now", async () => {
    const { a, b, dir } = await make("upstream");
    const c = await standby(a, "third");
    let p = serve(dir, b.url);
    try {
      await ready(p, a);
      await p.stop();
      raiseLimit(dir);
      p = serve(dir, b.url);
      await ready(p);
      a.exec("SELECT pg_switch_wal()");
      const at = a.exec("SELECT pg_current_wal_lsn()");
      const has = (db: Server) => db.exec(`SELECT pg_last_wal_replay_lsn() >= '${at}'`) === "t";
      await until("the standbys", async () => has(b) && has(c));
      pgCtl(a.dir, "-m", "immediate", "stop");
      pgCtl(c.dir, "promote");
      // It neither starts again nor takes over.
      b.exec(
        `ALTER SYSTEM SET primary_conninfo = 'host=127.0.0.1 port=${c.port} user=app dbname=postgres'`,
      );
      b.exec("ALTER SYSTEM SET primary_slot_name = ''");
      b.exec("SELECT pg_reload_conf()");
      c.exec("INSERT INTO t VALUES (5, 'new')");
      // It looks once a minute.
      await until(p.log, async () => p.log().includes("the failover lost changes"), 80);
      await ready(p, c, 2);
      await isEqual(p, dir, c, 1000);
    } finally {
      await p.stop();
    }
  }, 180_000);

  test.concurrent("an address that leads to the primary for a while, and back", async () => {
    const { a, b, dir } = await make("proxy");
    const front = await freePort();
    const link = await openLink(front, () => b.port, true);
    const p = serve(dir, a.url.replace(String(a.port), String(front)));
    const lead = (to: Server): void => {
      link.to = () => to.port;
      link.cut();
    };
    const end = storm(a);
    try {
      await ready(p, a);
      lead(a);
      await ready(p, undefined, 2);
      expect(slots(a)).toBe("talonsearch_postgres");
      await Bun.sleep(1000);
      // To the slot that it left there, which has more than is needed.
      lead(b);
      await ready(p, undefined, 3);
      expect(times(p, "filled from")).toBe(2);
      await end();
      await isEqual(p, dir, a, 1000);
    } finally {
      await end();
      await p.stop();
      link.close();
    }
  }, 150_000);

  test.concurrent("waits a while when the primary's address leads to a standby", async () => {
    const { a, b, dir } = await make("early");
    const front = await freePort();
    const link = await openLink(front, () => a.port, true);
    const p = serve(dir, a.url.replace(String(a.port), String(front)));
    try {
      await ready(p);
      await until("the copy of the slot", b.hasSlot, 60);
      await isEqual(p, dir, a, 1000);
      const at = a.exec("SELECT pg_current_wal_insert_lsn()");
      const has = async () => b.exec(`SELECT pg_last_wal_replay_lsn() >= '${at}'`) === "t";
      await until("the standby", has);
      // Longer than the limit stays ahead.
      await Bun.sleep(6000);
      link.to = () => b.port;
      pgCtl(a.dir, "-m", "fast", "stop");
      await p.says("leads to a standby now");
      pgCtl(b.dir, "promote");
      await ready(p, undefined, 2);
      expect(times(p, "filled from")).toBe(1);
      expect(slots(b)).toBe("talonsearch_postgres");
      await isEqual(p, dir, b, 1001);
    } finally {
      await p.stop();
      link.close();
    }
  }, 150_000);

  test.concurrent("misses nothing when its slot is moved while a later table is still read", async () => {
    const { a, b } = await make("moved");
    a.exec("ALTER TABLE other REPLICA IDENTITY FULL");
    const source = { url: "$DATABASE_URL" };
    const slow = "SELECT other.n AS id, 'x' AS title FROM other CROSS JOIN pg_sleep(8)";
    const dir = project("standby-moved-slot", {
      http: "none",
      indexes: {
        a: { source: { ...source, table: "t" } },
        b: { source: { ...source, query: slow, follow: { other: "n" } } },
      },
    });
    const p = serve(dir, b.url);
    const title = () => documents(path.join(dir, "talonsearch-data/a"))["0"]?.["title"];
    try {
      await until(
        p.log,
        async () => {
          a.exec("SELECT pg_log_standby_snapshot()");
          return p.log().includes("`a` filled from");
        },
        40,
      );
      a.exec("UPDATE t SET title = 'after' WHERE id = 0");
      const lsn = a.exec("SELECT pg_current_wal_lsn()");
      const has = async () => b.exec(`SELECT pg_last_wal_replay_lsn() >= '${lsn}'`) === "t";
      await until("the standby", has);
      b.exec(
        "SELECT pg_replication_slot_advance(slot_name, pg_last_wal_replay_lsn()) FROM pg_replication_slots WHERE NOT synced",
      );
      expect(p.log()).not.toContain("`b` filled from");
      await ready(p, a);
      await until(p.log, async () => title() === "after");
    } finally {
      await p.stop();
    }
  }, 150_000);

  test.concurrent("says what to run on the primary, and keeps what it saw missing", async () => {
    const { a, b, dir } = await make("publication");
    const ends = async (): Promise<string> => {
      const q = serve(dir, b.url);
      await until(q.log, async () => q.process.exitCode !== null);
      return q.log();
    };
    const isThere = async (sql: string): Promise<void> => {
      a.exec(sql);
      const at = a.exec("SELECT pg_current_wal_lsn()");
      const has = async () => b.exec(`SELECT pg_last_wal_replay_lsn() >= '${at}'`) === "t";
      await until("the standby", has);
    };
    await isThere("DROP PUBLICATION talonsearch");
    const sql = 'CREATE PUBLICATION "talonsearch" FOR TABLE "public"."t"';
    expect(await ends()).toContain(`run this on the primary as the table owner`);
    expect(await ends()).toContain(sql);
    await isThere(sql);
    let p = serve(dir, b.url);
    try {
      await ready(p, a);
      await p.stop();
      await isThere("ALTER PUBLICATION talonsearch SET (publish = 'insert, update')");
      a.exec("DELETE FROM t WHERE id = 0");
      expect(await ends()).toContain("leaves out some kinds of changes");
      await isThere(
        "ALTER PUBLICATION talonsearch SET (publish = 'insert, update, delete, truncate')",
      );
      p = serve(dir, b.url);
      await ready(p, a);
      expect(rowsIn(dir)).toEqual({});
      await isEqual(p, dir, a, 1000);
    } finally {
      await p.stop();
    }
  }, 150_000);

  test.concurrent("an address names one server", async () => {
    const dir = project("standby-address", {
      http: "none",
      indexes: { t: { source: { url: "$DATABASE_URL", table: "t" } } },
    });
    for (const rest of ["127.0.0.1:1,127.0.0.1:2/d", "127.0.0.1:1/d?target_session_attrs=any"]) {
      const p = serve(dir, `postgres://app@${rest}`);
      await until(p.log, async () => p.process.exitCode !== null);
      expect(p.log()).toContain("a database url names one server");
    }
  }, 30_000);
});
