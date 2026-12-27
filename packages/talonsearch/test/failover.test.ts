// Two search servers follow a PostgreSQL primary whose standby takes over.
import { afterAll, describe, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { TalonHttpClient } from "../src/http.ts";
import { BIN, freePort, project, tmpDir, until } from "./cli.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

describe.skipIf(!PG_BIN)("PostgreSQL failover", () => {
  const started: string[] = [];
  const holders: ChildProcess[] = [];
  // Also after a scenario that failed before it had everything.
  afterAll(() => {
    holders.forEach((p) => p.kill("SIGKILL"));
    started.forEach((dir) => pgCtl(dir, "-m", "immediate", "stop"));
  });

  /** Two search servers follow one database through an address that moves to the new primary. */
  async function scenario(label: string, loseChanges: boolean) {
    const [portA, portB, front] = [await freePort(), await freePort(), await freePort()];
    const node = (port: number) => ({
      dir: path.join(tmpDir, `ha-${label}-${port}`),
      // Not a blocking call: a server that stops first sends its last changes through `proxy`.
      async ctl(...args: string[]) {
        const all = ["-D", this.dir, "-l", `${this.dir}.log`, "-w", ...args];
        const p = spawn(path.join(PG_BIN ?? "", "pg_ctl"), all, { stdio: "ignore" });
        if ((await new Promise((done) => p.on("close", done))) !== 0) {
          const log = fs.readFileSync(`${this.dir}.log`, "utf8");
          throw new Error(`pg_ctl ${args.join(" ")}: ${log.slice(-2000)}`);
        }
      },
      sql: (q: string) =>
        pgRun("psql", [
          `postgres://app@127.0.0.1:${port}/postgres`,
          "-qAtv",
          "ON_ERROR_STOP=1",
          "-c",
          q,
        ]),
    });
    const [a, b] = [node(portA), node(portB)];
    pgInit(
      a.dir,
      portA,
      "hot_standby_feedback=on\nsync_replication_slots=on\nwal_keep_size=64MB\n",
    );
    started.push(a.dir);
    await a.ctl("start");
    a.sql("CREATE TABLE t (id int PRIMARY KEY, title text)");
    a.sql("INSERT INTO t VALUES (1, 'First')");
    const conn = `host=127.0.0.1 port=${portA} user=app dbname=postgres`;
    pgRun("pg_basebackup", ["-D", b.dir, "-d", conn, "-R", "-C", "-S", "standby", "-c", "fast"]);
    fs.appendFileSync(path.join(b.dir, "postgresql.conf"), `port=${portB}\n`);
    started.push(b.dir);
    await b.ctl("start");

    let target = portA;
    const open = new Set<net.Socket>();
    const proxy = net.createServer((c) => {
      const up = net.connect(target, "127.0.0.1");
      for (const [x, y] of [
        [c, up],
        [up, c],
      ] as const) {
        open.add(x);
        x.on("error", () => y.destroy());
        x.on("close", () => {
          open.delete(x);
          y.destroy();
        });
        x.pipe(y);
      }
    });
    await new Promise<void>((done) => proxy.listen(front, "127.0.0.1", done));

    const servers = await Promise.all(
      ["one", "two"].map(async (name) => {
        const port = await freePort();
        // One follows the table itself, and one a query that reads it.
        const what =
          name === "one"
            ? { table: "t" }
            : { query: "SELECT id, title FROM t", follow: { t: "id" } };
        const dir = project(`ha-${label}-${name}`, {
          http: `127.0.0.1:${port}`,
          indexes: { t: { source: { url: "$DATABASE_URL", ...what, slot: `slot_${name}` } } },
        });
        const env = { DATABASE_URL: `postgres://app@127.0.0.1:${front}/postgres?sslmode=disable` };
        const s = {
          dir,
          log: "",
          proc: undefined as ChildProcess | undefined,
          start() {
            s.log = "";
            s.proc = spawn(BIN, ["serve"], { cwd: dir, env: { ...process.env, ...env } });
            s.proc.stderr?.on("data", (c) => (s.log += String(c)));
          },
          hits: async (q: string) =>
            (await new TalonHttpClient({ baseUrl: `http://127.0.0.1:${port}` }).search("t", q))
              .total_hits,
          stale: async () => {
            const r = await fetch(`http://127.0.0.1:${port}/health`);
            return ((await r.json()) as { stale?: string[] }).stale ?? [];
          },
        };
        return s;
      }),
    );
    const both = (what: string, ok: (s: (typeof servers)[number]) => Promise<boolean>) =>
      Promise.all(
        servers.map((s, i) =>
          until(
            () => `${what} on server ${i}: ${s.log}`,
            () => ok(s),
          ),
        ),
      );
    /** Stops a server and keeps its slot busy, so that it cannot follow when it starts again. */
    const hold = async (s: (typeof servers)[number] | undefined, slot: string) => {
      const old = s?.proc;
      old?.kill("SIGKILL");
      await until("the kill", async () => old?.signalCode !== null);
      const holder = spawn(path.join(PG_BIN ?? "", "pg_recvlogical"), [
        ...["-d", `postgres://app@127.0.0.1:${portA}/postgres`, "-S", slot, "--start"],
        ...["-f", "/dev/null", "-o", "proto_version=1", "-o", "publication_names=talonsearch"],
      ]);
      holders.push(holder);
      await until(
        "the slot to be held",
        async () =>
          a.sql(`SELECT active FROM pg_replication_slots WHERE slot_name='${slot}'`) === "t",
      );
      return holder;
    };
    try {
      servers.forEach((s) => s.start());
      await both("the first fill", async (s) => (await s.stale()).length === 0);
      a.sql("INSERT INTO t VALUES (2, 'Second')");
      await both("a live change", async (s) => (await s.hits("second")) === 1);
      if (!loseChanges) {
        // A routine restart ends the stream politely, which must not end `serve`.
        await a.ctl("-m", "fast", "restart");
        a.sql("INSERT INTO t VALUES (5, 'Fifth')");
        await both("a change after a restart", async (s) => (await s.hits("fifth")) === 1);
        for (const s of servers) {
          expect(s.proc?.exitCode).toBeNull();
        }

        // While something else holds its slot, a server is behind and says so.
        const [, two] = servers;
        const holder = await hold(two, "slot_two");
        two?.start();
        await until("a longer wait", async () => two?.log.includes("trying again in 4s"));
        expect(await two?.stale()).toEqual(["t"]);
        expect(two?.log).not.toContain("following changes");
        holder.kill("SIGKILL");
        await both("both to follow again", async (s) => (await s.stale()).length === 0);
      }

      // PostgreSQL copies slots after a pause that grows to 30 seconds while nothing changes. Reading
      // its settings again ends the pause.
      await until(
        "the slots to reach the standby",
        async () => {
          a.sql("SELECT pg_log_standby_snapshot()");
          b.sql("SELECT pg_reload_conf()");
          return (
            b.sql("SELECT count(*) FROM pg_replication_slots WHERE synced AND NOT temporary") ===
            "2"
          );
        },
        60,
      );
      const caughtUp = () => {
        const at = a.sql("SELECT pg_current_wal_lsn()");
        return until(
          "the standby to catch up",
          async () => b.sql(`SELECT pg_last_wal_replay_lsn() >= '${at}'`) === "t",
        );
      };
      await caughtUp();

      if (loseChanges) {
        // This change reaches the search servers but never the standby.
        // One server gets it by reading the table, while its saved position stays where it was.
        const [one] = servers;
        const holder = await hold(one, "slot_one");
        await caughtUp();
        await b.ctl("-m", "fast", "stop");
        a.sql("INSERT INTO t VALUES (3, 'Phantom')");
        fs.rmSync(path.join(one?.dir ?? "", "talonsearch-data", ".t.fill"));
        one?.start();
        await both("the change that will be lost", async (s) => (await s.hits("phantom")) === 1);
        holder.kill("SIGKILL");
      } else {
        // Each says on disk how far it may be. A server that has just read rows takes the end of the log in the
        // memory of the primary, whose last record may not have left it: here the list of running
        // transactions from above. It would then be right to read all again.
        const has = () => BigInt(b.sql("SELECT pg_last_wal_replay_lsn() - '0/0'"));
        await both("the standby to have what it has", async (s) => {
          const data = path.join(s.dir, "talonsearch-data");
          const file = fs.readdirSync(data).find((f) => /^\.pg-.*\.server$/.test(f)) ?? "";
          const limit = fs.readFileSync(path.join(data, file), "utf8").split(" ").at(-1);
          return BigInt(limit ?? "") <= has();
        });
      }
      await a.ctl("-m", "immediate", "stop");
      await both("noticing", async (s) => (await s.stale()).includes("t"));
      // One server restarts while no database is there. Both keep answering.
      const old = servers[0]?.proc;
      old?.kill("SIGKILL");
      await until("the kill", async () => old?.signalCode !== null);
      servers[0]?.start();
      await both("answering without a database", async (s) => (await s.hits("second")) === 1);

      if (loseChanges) {
        await b.ctl("start");
      }
      target = portB;
      // Until it is promoted, the standby must not be taken for the primary.
      await Bun.sleep(1500);
      expect(await servers[1]?.stale()).toEqual(["t"]);
      await b.ctl("promote");
      b.sql("INSERT INTO t VALUES (4, 'Fourth')");
      await both("the new primary", async (s) => (await s.hits("fourth")) === 1);
      await both("health", async (s) => (await s.stale()).length === 0);
      for (const s of servers) {
        expect(await s.hits("phantom")).toBe(0);
        expect(s.log.includes("lost changes this index already had")).toBe(loseChanges);
        expect(s.log.includes("reading the tables again")).toBe(loseChanges);
      }
    } finally {
      servers.forEach((s) => s.proc?.kill("SIGKILL"));
      open.forEach((s) => s.destroy());
      proxy.close();
    }
  }

  // Each scenario has its own servers, ports and folders, and spends most of its time waiting.
  test.concurrent(
    "two servers keep answering and carry on where they were",
    () => scenario("clean", false),
    150_000,
  );

  test.concurrent(
    "changes the failover lost disappear from the index",
    () => scenario("lost", true),
    150_000,
  );
});
