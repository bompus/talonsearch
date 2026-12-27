// Follows a standby of PostgreSQL, and goes from one server to another.
import { afterAll, describe, expect, test } from "bun:test";
import { spawn } from "node:child_process";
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
import { documents, openLink, start } from "./link.ts";
import { PG_BIN, pgCtl } from "./postgres.ts";

describe.skipIf(!PG_BIN)("PostgreSQL, from a standby", () => {
  afterAll(stopServers);
  const url = (kind: string, ...servers: Server[]): string =>
    `postgres://app@${servers.map((s) => `127.0.0.1:${s.port}`).join(",")}/postgres${kind && `?target_session_attrs=${kind}`}`;
  /** Only follows, so READY means that the index is filled. */
  const follower = (name: string): string =>
    project(`standby-${name}`, {
      http: "none",
      indexes: { t: { source: { url: "$DATABASE_URL", slot: "talonsearch", table: "t" } } },
    });
  /** Without the number of the data directory. */
  const slots = (db: Server): string => named(db).replace(/_[0-9a-f]{8}(?=_|$)/gm, "");
  const named = (db: Server): string =>
    db.exec(
      "SELECT coalesce(string_agg(slot_name, ' ' ORDER BY slot_name), 'none') FROM pg_replication_slots WHERE slot_type = 'logical' AND NOT coalesce((to_jsonb(pg_replication_slots)->>'synced')::boolean AND pg_is_in_recovery(), false)",
    );
  const ready = (p: ReturnType<typeof start>, seconds = 40) =>
    until(p.log, async () => /^READY$/m.test(p.log()), seconds);
  /** Until the index has what a last change of `db` brings, and then compares all. */
  const isEqual = async (p: ReturnType<typeof start>, dir: string, db: Server, id: number) => {
    db.exec(`INSERT INTO t VALUES (${id}, 'last')`);
    await until(p.log, async () => String(id) in rowsIn(dir), 40);
    expect(rowsIn(dir)).toEqual(rowsOf(db));
  };

  test.concurrent("fills and follows from the standby, and leaves nothing on the primary", async () => {
    const a = await primary("from");
    const b = await standby(a);
    const dir = follower("from");
    const alone = start("talonsearch", ["serve"], follower("alone"), url("", b));
    await alone.says("add target_session_attrs=prefer-standby to the url");
    await alone.stop();

    // The primary does nothing else, so the slot waits for a snapshot that it writes when asked.
    let p = start("talonsearch", ["serve"], dir, url("prefer-standby", a, b));
    const end = storm(a);
    try {
      await ready(p);
      expect(p.log()).toContain(`taking the standby 127.0.0.1:${b.port}`);
      expect([slots(a), slots(b)]).toEqual(["none", "talonsearch_standby"]);
      for (let i = 0; i < 4; i++) {
        await Bun.sleep(200 + Math.random() * 300);
        await kill(p);
        p = start("talonsearch", ["serve"], dir, url("prefer-standby", a, b));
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

  test.concurrent("goes on when the standby that it follows becomes the primary", async () => {
    const a = await primary("promoted");
    const b = await standby(a);
    const dir = follower("promoted");
    // Only the primary can make it, and its address is not given.
    a.exec("CREATE PUBLICATION talonsearch FOR TABLE t");
    let p = start("talonsearch", ["serve"], dir, url("prefer-standby", b));
    let end = storm(a);
    try {
      // The primary writes a snapshot only every 15 seconds, and nobody can ask it for one.
      await ready(p, 90);
      pgCtl(a.dir, "-m", "fast", "stop");
      await end();
      pgCtl(b.dir, "promote");
      end = storm(b);
      // To the slot of a primary, which its own standbys copy.
      await until(
        () => `${slots(b)}: ${p.log()}`,
        async () => slots(b) === "talonsearch",
        60,
      );
      await kill(p);
      p = start("talonsearch", ["serve"], dir, url("prefer-standby", b));
      await ready(p);
      await end();
      await isEqual(p, dir, b, 1000);
      expect(b.exec("SELECT failover FROM pg_replication_slots")).toBe("t");
      expect(p.log()).not.toContain("filled from");
    } finally {
      await end();
      await p.stop();
    }
  }, 150_000);

  test.concurrent("goes to the primary while the standby is away, and back without reading again", async () => {
    const a = await primary("away");
    const b = await standby(a);
    const dir = project("standby-away", {
      http: "none",
      indexes: {
        t: { source: { url: "$DATABASE_URL", slot: "talonsearch", table: "t" } },
        q: {
          source: {
            url: "$DATABASE_URL",
            slot: "talonsearch",
            query: "SELECT id, title FROM t",
            follow: { t: "id" },
          },
        },
      },
    });
    const p = start("talonsearch", ["serve"], dir, url("prefer-standby", a, b));
    const end = storm(a);
    try {
      await ready(p);
      pgCtl(b.dir, "-m", "immediate", "stop");
      await p.says(`taking the primary 127.0.0.1:${a.port}`);
      await until(p.log, async () => p.log().split("following changes").length === 3, 40);
      expect(slots(a)).toBe("talonsearch");
      const before = p.log().length;
      // It is behind what the indexes have all the time.
      fs.appendFileSync(path.join(b.dir, "postgresql.conf"), "recovery_min_apply_delay = 700ms\n");
      pgCtl(b.dir, "start");
      await until(
        () => `${slots(a)}: ${p.log()}`,
        async () => p.log().slice(before).includes("following changes") && slots(a) === "none",
        150,
      );
      const since = p.log().slice(before);
      expect(since).toContain(`taking the standby 127.0.0.1:${b.port}`);
      expect(since).not.toContain("filled from");
      expect(since).not.toContain("lost the database");
      await end();
      await isEqual(p, dir, a, 1000);
      const byQuery = () => documents(path.join(dir, "talonsearch-data/q"));
      await until(p.log, async () => "1000" in byQuery());
      const found = Object.entries(byQuery()).map(([id, d]) => [id, d["title"]]);
      expect(Object.fromEntries(found)).toEqual(rowsOf(a));
    } finally {
      await end();
      await p.stop();
    }
  }, 240_000);

  test.concurrent("finds the new primary by itself, and keeps away from the old one", async () => {
    const a = await primary("both");
    const b = await standby(a);
    const dir = follower("both");
    let p = start("talonsearch", ["serve"], dir, url("", a, b));
    let end = storm(a);
    try {
      await ready(p);
      await until("the copy of the slot", b.hasSlot, 60);
      await end();
      const at = a.exec("SELECT pg_current_wal_lsn()");
      await until(
        "the standby",
        async () => b.exec(`SELECT pg_last_wal_replay_lsn() >= '${at}'`) === "t",
      );
      pgCtl(a.dir, "-m", "immediate", "stop");
      pgCtl(b.dir, "promote");
      end = storm(b);
      await until(p.log, async () => p.log().split("following changes").length === 3, 60);
      expect(p.log().split("filled from")).toHaveLength(2);
      await end();
      // The old one is there again, with a change that the new one does not have.
      pgCtl(a.dir, "start");
      a.exec("INSERT INTO t VALUES (7777, 'lost')");
      await kill(p);
      p = start("talonsearch", ["serve"], dir, url("", a, b));
      await ready(p);
      expect(p.log()).toContain(`taking the primary 127.0.0.1:${b.port}`);
      await isEqual(p, dir, b, 1000);
      // Its slot would make it keep changes for ever.
      await until("no slot there", async () => slots(a) === "none", 90);
      await p.stop();
      // Even when only the old one answers.
      pgCtl(b.dir, "-m", "immediate", "stop");
      p = start("talonsearch", ["serve"], dir, url("", a, b));
      await p.says(`127.0.0.1:${a.port} is behind a server that took over from it`);
      expect(rowsIn(dir)).not.toHaveProperty("7777");
    } finally {
      await end();
      await p.stop();
    }
  }, 240_000);

  test.concurrent("reads again when the primary removes what the slot of a standby needs", async () => {
    const a = await primary("conflict");
    const b = await standby(a);
    const dir = follower("conflict");
    // Only the primary can make it, and its address is not given.
    a.exec("CREATE PUBLICATION talonsearch FOR TABLE t");
    let p = start("talonsearch", ["serve"], dir, url("standby", b));
    a.exec("SELECT pg_log_standby_snapshot()");
    try {
      await until("the slot", async () => {
        a.exec("SELECT pg_log_standby_snapshot()");
        return /^READY$/m.test(p.log());
      });
      await p.stop();
      b.exec("ALTER SYSTEM SET hot_standby_feedback = off");
      pgCtl(b.dir, "-m", "fast", "restart");
      await until("the slot to be lost", async () => {
        a.exec("CREATE TABLE gone (n int)");
        a.exec("DROP TABLE gone");
        a.exec("VACUUM FULL pg_class");
        a.exec("DELETE FROM t WHERE id = 0");
        return b.exec("SELECT wal_status FROM pg_replication_slots") === "lost";
      });
      a.exec("INSERT INTO t VALUES (1, 'meanwhile')");
      p = start("talonsearch", ["serve"], dir, url("standby", b));
      await until("the new slot", async () => {
        a.exec("SELECT pg_log_standby_snapshot()");
        return /^READY$/m.test(p.log());
      });
      expect(p.log()).toContain("reading the tables again");
      await isEqual(p, dir, a, 1000);
    } finally {
      await p.stop();
    }
  }, 150_000);

  test.concurrent("has a commit that the primary still holds back", async () => {
    const a = await primary("late");
    const b = await standby(a);
    a.exec("CREATE TABLE big (id int PRIMARY KEY, title text, intro text, body text)");
    a.exec("ALTER TABLE big ALTER body SET STORAGE EXTERNAL");
    a.exec("INSERT INTO big VALUES (1, 'Row', 'before', repeat('long ', 2000))");
    const dir = project("standby-late", {
      http: "none",
      indexes: {
        big: {
          fields: { title: "title", body: ["intro", "body"] },
          source: { url: "$DATABASE_URL", slot: "talonsearch", table: "big" },
        },
      },
    });
    const p = start("talonsearch", ["serve"], dir, url("prefer-standby", a, b));
    const sql = new Bun.SQL(a.url, { max: 1 });
    try {
      await ready(p);
      a.exec("ALTER SYSTEM SET synchronous_standby_names = 'nobody'");
      a.exec("SELECT pg_reload_conf()");
      let isDone = false;
      // The follower has to read this row itself, and the standby shows it.
      const commit = sql.unsafe("UPDATE big SET intro = 'after'").then(() => (isDone = true));
      const body = () => String(documents(path.join(dir, "talonsearch-data/big"))["1"]?.["body"]);
      await until(p.log, async () => body().startsWith("after"));
      expect(isDone).toBe(false);
      a.exec("ALTER SYSTEM RESET synchronous_standby_names");
      a.exec("SELECT pg_reload_conf()");
      await commit;
    } finally {
      await p.stop();
      await sql.close({ timeout: 0 });
    }
  }, 120_000);

  test.concurrent("misses nothing when its slot is moved while a later table is still read", async () => {
    const a = await primary("moved");
    const b = await standby(a);
    const source = { url: "$DATABASE_URL" };
    const slow = "SELECT other.n AS id, 'x' AS title FROM other CROSS JOIN pg_sleep(10)";
    const dir = project("standby-moved", {
      http: "none",
      indexes: {
        a: { source: { ...source, table: "t" } },
        b: { source: { ...source, query: slow, follow: { other: "n" } } },
      },
    });
    a.exec("ALTER TABLE other REPLICA IDENTITY FULL");
    const p = start("talonsearch", ["serve"], dir, url("prefer-standby", a, b));
    const title = () => documents(path.join(dir, "talonsearch-data/a"))["0"]?.["title"];
    try {
      await until(p.log, async () => p.log().includes("`a` filled from"), 40);
      a.exec("UPDATE t SET title = 'after' WHERE id = 0");
      const lsn = a.exec("SELECT pg_current_wal_lsn()");
      const has = async () => b.exec(`SELECT pg_last_wal_replay_lsn() >= '${lsn}'`) === "t";
      await until("the standby", has);
      b.exec(
        "SELECT pg_replication_slot_advance(slot_name, pg_last_wal_replay_lsn()) FROM pg_replication_slots",
      );
      expect(p.log()).not.toContain("`b` filled from");
      await ready(p, 60);
      await until(p.log, async () => title() === "after");
    } finally {
      await p.stop();
    }
  }, 150_000);

  test.concurrent("an old slot misses nothing after all was read again", async () => {
    const a = await primary("old-slot");
    const b = await standby(a);
    const dir = follower("old-slot");
    const at = url("prefer-standby", a, b);
    const sql = new Bun.SQL(a.url, { max: 1 });
    let p = start("talonsearch", ["serve"], dir, at);
    try {
      await ready(p);
      await p.stop();
      // Its slot stays there, and all goes on at the primary.
      pgCtl(b.dir, "-m", "fast", "stop");
      p = start("talonsearch", ["serve"], dir, at);
      await ready(p);
      await p.stop();
      // This is under way when updates are left out, and also when they are not any more.
      a.exec("ALTER PUBLICATION talonsearch SET (publish = 'insert')");
      const ends = Promise.withResolvers<void>();
      const under = sql.begin(async (tx) => {
        await tx.unsafe("UPDATE t SET title = 'meanwhile' WHERE id = 0");
        await ends.promise;
      });
      p = start("talonsearch", ["serve"], dir, at);
      await until(p.log, async () => p.process.exitCode !== null);
      expect(p.log()).toContain("leaves out some kinds of changes");
      a.exec("ALTER PUBLICATION talonsearch SET (publish = 'insert, update, delete, truncate')");
      p = start("talonsearch", ["serve"], dir, at);
      await Bun.sleep(1500);
      expect(p.log()).not.toContain("READY");
      ends.resolve();
      await under;
      await ready(p);
      await isEqual(p, dir, a, 1000);
      await p.stop();

      a.exec("UPDATE t SET title = 'then' WHERE id = 1000");
      pgCtl(b.dir, "start");
      p = start("talonsearch", ["serve"], dir, at);
      await ready(p);
      expect(p.log()).toContain(`taking the standby 127.0.0.1:${b.port}`);
      expect(p.log()).not.toContain("filled from");
      await isEqual(p, dir, a, 1001);
    } finally {
      await p.stop();
      await sql.close({ timeout: 0 });
    }
  }, 150_000);

  test.concurrent("notices that a third server lacks what the followed standby had", async () => {
    const a = await primary("third");
    const b = await standby(a);
    const c = await standby(a, "third");
    const dir = follower("third");
    let p = start("talonsearch", ["serve"], dir, url("prefer-standby", a, b, c));
    try {
      await ready(p);
      expect(p.log()).toContain(`taking the standby 127.0.0.1:${b.port}`);
      const at = a.exec("SELECT pg_current_wal_lsn()");
      await until(
        "the third",
        async () => c.exec(`SELECT pg_last_wal_replay_lsn() >= '${at}'`) === "t",
      );
      pgCtl(c.dir, "-m", "fast", "stop");
      a.exec("INSERT INTO t VALUES (5, 'phantom')");
      await until(p.log, async () => "5" in rowsIn(dir));
      await p.stop();
      pgCtl(a.dir, "-m", "immediate", "stop");
      pgCtl(b.dir, "-m", "immediate", "stop");
      pgCtl(c.dir, "start");
      pgCtl(c.dir, "promote");
      c.exec("INSERT INTO t SELECT g, 'new' FROM generate_series(100, 200) g");
      p = start("talonsearch", ["serve"], dir, url("prefer-standby", a, b, c));
      await ready(p);
      expect(p.log()).toContain("the failover lost changes this index already had");
      await isEqual(p, dir, c, 1000);
      expect(rowsIn(dir)).not.toHaveProperty("5");
    } finally {
      await p.stop();
    }
  }, 150_000);

  test.concurrent("reads again when a standby takes over before it has what the index has", async () => {
    const a = await primary("behind");
    const b = await standby(a);
    const dir = follower("behind");
    const at = url("prefer-standby", a, b);
    let p = start("talonsearch", ["serve"], dir, at);
    try {
      await ready(p);
      await p.stop();
      // As if the index had more of the primary than the standby ever gets.
      const data = path.join(dir, "talonsearch-data");
      const name = fs.readdirSync(data).find((f) => /^\.pg-.*\.server$/.test(f)) ?? "";
      const text = fs.readFileSync(path.join(data, name), "utf8").split(" ");
      const limit = String(Number(text.pop()) + 1e9);
      fs.writeFileSync(path.join(data, name), [...text, limit].join(" "));
      pgCtl(a.dir, "-m", "immediate", "stop");
      p = start("talonsearch", ["serve"], dir, at);
      await ready(p);
      expect(p.log()).not.toContain("filled from");
      pgCtl(b.dir, "promote");
      await p.says("the failover lost changes this index already had");
      await until(p.log, async () => p.log().split("following changes").length === 3, 60);
      await isEqual(p, dir, b, 1000);
    } finally {
      await p.stop();
    }
  }, 150_000);

  test.concurrent("asks the primary for what a standby cannot do, also when only standbys are wanted", async () => {
    const a = await primary("only");
    const b = await standby(a);
    const dir = follower("only");
    const p = start("talonsearch", ["serve"], dir, url("standby", a, b));
    try {
      await ready(p);
      expect(p.log()).toContain(`taking the standby 127.0.0.1:${b.port}`);
      expect([slots(a), slots(b)]).toEqual(["none", "talonsearch_standby"]);
      await isEqual(p, dir, a, 1000);
    } finally {
      await p.stop();
    }
  }, 120_000);

  test.concurrent("takes a publication that a standby does not have yet", async () => {
    const a = await primary("delayed");
    const b = await standby(a, "standby", "recovery_min_apply_delay = 3s\n");
    const dir = follower("delayed");
    a.exec("CREATE PUBLICATION talonsearch FOR TABLE t");
    const p = start("talonsearch", ["serve"], dir, url("prefer-standby", a, b));
    try {
      await ready(p, 60);
      expect(p.log()).toContain(`taking the standby 127.0.0.1:${b.port}`);
      expect(fs.readFileSync(`${a.dir}.log`, "utf8")).not.toContain("already exists");
      await isEqual(p, dir, a, 1000);
    } finally {
      await p.stop();
    }
  }, 120_000);

  test.concurrent("goes on when the primary is lost while a slot is made on the standby", async () => {
    const a = await primary("making");
    const b = await standby(a);
    pgCtl(b.dir, "-m", "fast", "stop");
    const dir = follower("making");
    const p = start("talonsearch", ["serve"], dir, url("prefer-standby", a, b));
    const sql = new Bun.SQL(a.url, { max: 1 });
    try {
      await ready(p);
      // The new slot has to wait for the end of this one.
      const held = sql.begin(async (tx) => {
        await tx.unsafe("INSERT INTO other VALUES (5)");
        await tx.unsafe("SELECT pg_sleep(300)");
      });
      held.catch(() => {});
      pgCtl(b.dir, "start");
      await until(p.log, async () => p.log().includes("making a slot on the standby"), 45);
      await Bun.sleep(3000);
      expect(p.log().split("following changes")).toHaveLength(2);
      const maker = () =>
        b.exec("SELECT active_pid FROM pg_replication_slots WHERE slot_name LIKE '%_standby'");
      const first = maker();
      expect(first).not.toBe("");
      pgCtl(a.dir, "-m", "immediate", "stop");
      await p.says("lost the database");
      // What was begun for the last server ends, before anything is done at the next one.
      await until(p.log, async () => maker() !== first, 10);
      pgCtl(b.dir, "promote");
      await until(p.log, async () => p.log().split("following changes").length === 3, 60);
      expect(p.process.exitCode).toBeNull();
      await isEqual(p, dir, b, 1000);
      await until(
        () => `${slots(b)}: ${p.log()}`,
        async () => slots(b) === "talonsearch",
        60,
      );
    } finally {
      await p.stop();
      await sql.close({ timeout: 0 });
    }
  }, 180_000);

  test.concurrent("reads all from another cluster at the same addresses, also after a failover", async () => {
    const a = await primary("replaced");
    const b = await standby(a);
    const dir = follower("replaced");
    const at = url("", a, b);
    let p = start("talonsearch", ["serve"], dir, at);
    try {
      await ready(p);
      pgCtl(a.dir, "-m", "fast", "stop");
      pgCtl(b.dir, "promote");
      await until(p.log, async () => p.log().split("following changes").length === 3, 60);
      await p.stop();
      pgCtl(b.dir, "-m", "fast", "stop");
      const other = await primary("replacing", a.port);
      other.exec("INSERT INTO t VALUES (3, 'other')");
      p = start("talonsearch", ["serve"], dir, at);
      await ready(p);
      expect(p.log()).toContain("filled from");
      await isEqual(p, dir, other, 1000);
    } finally {
      await p.stop();
    }
  }, 150_000);

  // Somebody still writes to the old primary after its standby has taken over.
  const old = "INSERT INTO t VALUES (7777, 'of the old one')";
  const splits = [
    ["with both in the address", "had its last changes", true, true],
    ["with both in the address", "had not", true, false],
    ["with one address that then leads to the new one", "had its last changes", false, true],
    ["with one address that then leads to the new one", "had not", false, false],
  ] as const;
  test.concurrent.each(splits)(
    "leaves an old primary that goes on, %s, when the index %s",
    async (_, __, isBoth, hasOld) => {
      const name = `split-${isBoth ? "both" : "one"}-${hasOld ? "had" : "not"}`;
      const a = await primary(name);
      const b = await standby(a);
      const front = await freePort();
      const link = await openLink(front, () => a.port, true);
      const at = isBoth ? url("", a, b) : url("", { ...a, port: front });
      const dir = follower(name);
      let p = start("talonsearch", ["serve"], dir, at);
      let end = storm(a);
      let endOld = async (): Promise<void> => {};
      try {
        await ready(p);
        await until("the copy of the slot", b.hasSlot, 60);
        await end();
        const lsn = a.exec("SELECT pg_current_wal_lsn()");
        const isThere = async (): Promise<boolean> =>
          b.exec(`SELECT pg_last_wal_replay_lsn() >= '${lsn}'`) === "t";
        await until("the standby", isThere);
        if (!hasOld) {
          await until(p.log, async () => Bun.deepEquals(rowsIn(dir), rowsOf(a)));
          // Until then it does not know for sure that it has nothing newer.
          await Bun.sleep(6000);
          await p.stop();
        }
        pgCtl(b.dir, "promote");
        a.exec(old);
        endOld = storm(a);
        end = storm(b);
        if (hasOld) {
          await until(p.log, async () => "7777" in rowsIn(dir));
          // The connection to the old one stays open.
          link.to = () => b.port;
          await until(p.log, async () => p.log().split("following changes").length === 3, 90);
          expect(p.log()).toContain("the failover lost changes this index already had");
        } else {
          link.to = () => b.port;
          p = start("talonsearch", ["serve"], dir, at);
          await ready(p);
          expect(p.log()).not.toContain("filled from");
        }
        await end();
        await isEqual(p, dir, b, 1000);
        // Nothing more comes from there, also after the next look.
        await Bun.sleep(isBoth ? 32_000 : 1000);
        expect(rowsIn(dir)).toEqual(rowsOf(b));
        if (isBoth) {
          await until(p.log, async () => slots(a) === "none", 60);
        }
      } finally {
        await Promise.all([end(), endOld()]);
        await p.stop();
        link.close();
      }
    },
    180_000,
  );

  test.concurrent("drops only a slot of its own that nobody uses", async () => {
    const a = await primary("slots");
    const b = await standby(a);
    const dir = follower("slots");
    const at = url("prefer-standby", a, b);
    // Of someone else, with the name that is configured, and one that looks like ours.
    a.exec("SELECT pg_create_logical_replication_slot('talonsearch', 'pgoutput')");
    a.exec("SELECT pg_create_logical_replication_slot('talonsearch_00000000', 'pgoutput')");
    const others = "talonsearch talonsearch_00000000";
    const file = (): string => {
      const data = path.join(dir, "talonsearch-data");
      return path.join(data, fs.readdirSync(data).find((f) => /^\.pg-.*\.slots$/.test(f)) ?? "");
    };
    let p = start("talonsearch", ["serve"], dir, at);
    let copied: typeof p | undefined;
    let user: ReturnType<typeof spawn> | undefined;
    try {
      await ready(p);
      await p.stop();
      const [first] = fs.readFileSync(file(), "utf8").split("\n");
      const own = `talonsearch_${first?.split(" ")[0]}`;
      expect(named(b)).toBe(`${own}_standby`);

      // As if it had been killed after it went away from the primary. A program uses the slot there.
      a.exec(`SELECT pg_create_logical_replication_slot('${own}', 'pgoutput')`);
      const more = [own, "talonsearch", "talonsearch_00000000"];
      fs.appendFileSync(file(), more.map((s) => `\n127.0.0.1 ${a.port} ${s}`).join(""));
      const bin = path.join(PG_BIN ?? "", "pg_recvlogical");
      user = spawn(bin, [
        ...["-d", a.url, "-S", own, "--start", "-f", "-"],
        ...["-o", "proto_version=1", "-o", "publication_names=talonsearch"],
      ]);
      const isUsed = `SELECT active FROM pg_replication_slots WHERE slot_name = '${own}'`;
      await until("its user", async () => a.exec(isUsed) === "t");
      p = start("talonsearch", ["serve"], dir, at);
      await ready(p);
      await Bun.sleep(3000);
      expect(named(a).split(" ")).toContain(own);
      user.kill();
      await until(
        () => `${named(a)}: ${p.log()}`,
        async () => named(a) === others,
        60,
      );

      // A copy of the folder beside the first one.
      await p.stop();
      const copy = follower("slots-copy");
      fs.cpSync(dir, copy, { recursive: true });
      copied = start("talonsearch", ["serve"], copy, at);
      p = start("talonsearch", ["serve"], dir, at);
      await Promise.all([ready(p), ready(copied, 60)]);
      expect(copied.log()).toContain("is a copy of another folder");
      expect(p.log()).not.toContain("filled from");
      expect(named(b).split(" ")).toHaveLength(2);
      expect(named(b)).toContain(`${own}_standby`);
      expect(named(a)).toBe(others);
      a.exec("INSERT INTO t VALUES (1000, 'last')");
      for (const [q, d] of [
        [p, dir],
        [copied, copy],
      ] as const) {
        await until(q.log, async () => "1000" in rowsIn(d));
      }
    } finally {
      user?.kill();
      await Promise.all([p.stop(), copied?.stop()]);
    }
  }, 180_000);
});
