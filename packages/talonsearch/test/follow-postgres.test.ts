// Follows PostgreSQL with `talonsearch serve` and with `talonsearch-pg-cdc`.
import { describe, expect, test } from "bun:test";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { TalonNativeIndex } from "../src/native-bun.ts";
import { BIN, freePort, tmpDir, until } from "./cli.ts";
import { databaseSuite } from "./follow.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

if (PG_BIN) {
  let dir = "";
  databaseSuite(
    "PostgreSQL",
    async (d) => {
      dir = d;
      const port = await freePort();
      pgInit(dir, port);
      pgCtl(dir, "start");
      pgRun("createdb", ["-h", "127.0.0.1", "-p", String(port), "-U", "app", "shop"]);
      const url = `postgres://app@127.0.0.1:${port}/shop`;
      return { url, exec: (sql) => void pgRun("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]) };
    },
    () => pgCtl(dir, "-m", "immediate", "stop"),
  );
}

describe.skipIf(!PG_BIN)("talonsearch-pg-cdc", () => {
  test("reads rows with large values that it does not know over one connection", async () => {
    const dir = path.join(tmpDir, "db-large");
    const port = await freePort();
    pgInit(dir, port, "log_connections=on\nlog_line_prefix='%a|'\n");
    const url = `postgres://app@127.0.0.1:${port}/postgres`;
    const exec = (sql: string) => pgRun("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]);
    const mapping = path.join(tmpDir, "large.json");
    fs.writeFileSync(
      mapping,
      JSON.stringify({
        schema: "public",
        table: "t",
        id_col: "id",
        title_col: "title",
        body_col: "body",
        soft_delete_col: "gone",
      }),
    );
    const index = path.join(tmpDir, "large-index");
    let follower: ChildProcess | null = null;
    try {
      pgCtl(dir, "start");
      exec("CREATE TABLE t (id int PRIMARY KEY, title text, body text, gone boolean)");
      exec("ALTER TABLE t ALTER body SET STORAGE EXTERNAL");
      exec(
        "INSERT INTO t SELECT g, 'old', repeat('filler ', 1000) || 'body' || g FROM generate_series(1, 300) g",
      );
      exec("CREATE PUBLICATION p FOR TABLE t");
      let log = "";
      follower = spawn(path.join(path.dirname(BIN), "talonsearch-pg-cdc"), [
        ...["--url", url, "--slot", "s", "--publication", "p", "--mapping", mapping],
        ...["--index-dir", index, "--create-slot", "--print-ready"],
      ]);
      follower.stdout?.on("data", (c) => (log += String(c)));
      follower.stderr?.on("data", (c) => (log += String(c)));
      await until("the stream", async () => log.includes("READY"));
      const connections = (): number =>
        fs.readFileSync(`${dir}.log`, "utf8").match(/connection authorized/g)?.length ?? 0;
      const found = async (query: string, want: number): Promise<void> => {
        using reader = TalonNativeIndex.openReadOnlyLive(index);
        await until(
          () => `${want} of ${query}: ${log}`,
          async () => reader.search(query, { need_exact_total: true }).total_hits === want,
        );
      };

      const before = connections();
      // The index was not filled first, so it has none of these texts, and the changes lack them.
      exec("UPDATE t SET title = 'renamed' WHERE id <= 200");
      await found("renamed", 200);
      await found("body77", 1);
      // `psql` and the follower's, which may be there already for its look at the settings.
      expect(connections() - before).toBeLessThanOrEqual(2);

      // A connection that ended is opened again, and the stream goes on.
      const ended = connections();
      exec(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()",
      );
      exec("UPDATE t SET title = 'again', gone = id > 250 WHERE id > 200");
      await found("again", 50);
      await found("body222", 1);
      await found("body277", 0);
      expect(connections() - ended).toBe(3);
      expect(log).not.toContain("reconnecting");
    } finally {
      follower?.kill("SIGKILL");
      pgCtl(dir, "-m", "immediate", "stop");
    }
  }, 60_000);

  test("reads the right row for an ID with backslashes and quotes", async () => {
    const dir = path.join(tmpDir, "db-ids");
    const port = await freePort();
    // With this setting a backslash in a plain literal starts an escape. PostgreSQL 19 has only "on".
    const version = Number(/ (\d+)/.exec(pgRun("postgres", ["--version"]))?.[1]);
    pgInit(dir, port, version < 19 ? "standard_conforming_strings=off\n" : "");
    const url = `postgres://app@127.0.0.1:${port}/postgres`;
    const exec = (sql: string) => pgRun("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]);
    const mapping = path.join(tmpDir, "ids.json");
    const columns = { id_col: "id", title_col: "title", body_col: "body" };
    fs.writeFileSync(mapping, JSON.stringify({ schema: "public", table: "t", ...columns }));
    const index = path.join(tmpDir, "ids-index");
    TalonNativeIndex.openOrCreate(index, { schema: { id_type: "string" } }).close();
    let follower: ChildProcess | null = null;
    try {
      pgCtl(dir, "start");
      exec("CREATE TABLE t (id text PRIMARY KEY, title text, body text)");
      exec("ALTER TABLE t ALTER body SET STORAGE EXTERNAL");
      // Dollar quotes leave backslashes alone.
      const ids = ["a\\tb", "a\tb", "a\\'b", "a'b", "a\\"];
      const rows = ids.map(
        (id, i) => `($q$${id}$q$, 'old', repeat('filler ', 1000) || 'body${i}')`,
      );
      exec(`INSERT INTO t VALUES ${rows.join(", ")}`);
      exec("CREATE PUBLICATION p FOR TABLE t");
      let log = "";
      follower = spawn(path.join(path.dirname(BIN), "talonsearch-pg-cdc"), [
        ...["--url", url, "--slot", "s", "--publication", "p", "--mapping", mapping],
        ...["--index-dir", index, "--create-slot", "--print-ready"],
      ]);
      follower.stdout?.on("data", (c) => (log += String(c)));
      follower.stderr?.on("data", (c) => (log += String(c)));
      await until("the stream", async () => log.includes("READY"));

      // The index was not filled first, so the follower has to read each row.
      using reader = TalonNativeIndex.openReadOnlyLive<{ body: string }, string>(index);
      for (const [i, id] of ids.entries()) {
        exec(`UPDATE t SET title = 'renamed' WHERE id = $q$${id}$q$`);
        const doc = await until(
          () => `${JSON.stringify(id)}: ${log}`,
          async () => reader.getDoc(id),
          5,
        );
        expect([id, doc.body.split(" ").at(-1)]).toEqual([id, `body${i}`]);
        expect(reader.stats().l0_docs).toBe(i + 1);
      }
    } finally {
      follower?.kill("SIGKILL");
      pgCtl(dir, "-m", "immediate", "stop");
    }
  }, 60_000);

  test("waits for a starting server, and stops when its slot is replaced", async () => {
    const dir = path.join(tmpDir, "db-follower");
    const port = await freePort();
    pgInit(dir, port);
    const url = `postgres://app@127.0.0.1:${port}/postgres`;
    const exec = (sql: string) => pgRun("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]);
    const mapping = path.join(tmpDir, "follower.json");
    fs.writeFileSync(
      mapping,
      JSON.stringify({ schema: "public", table: "t", id_col: "id", title_col: "title" }),
    );
    let follower: ChildProcess | null = null;
    try {
      pgCtl(dir, "start");
      exec("CREATE TABLE t (id int PRIMARY KEY, title text)");
      exec("INSERT INTO t VALUES (1, 'First')");
      exec("CREATE PUBLICATION p FOR TABLE t");
      pgCtl(dir, "-m", "fast", "stop");

      let log = "";
      follower = spawn(path.join(path.dirname(BIN), "talonsearch-pg-cdc"), [
        ...["--url", url, "--slot", "s", "--publication", "p", "--mapping", mapping],
        ...["--index-dir", path.join(tmpDir, "follower-index")],
        ...["--create-slot", "--backfill", "--print-ready"],
      ]);
      follower.stdout?.on("data", (c) => (log += String(c)));
      follower.stderr?.on("data", (c) => (log += String(c)));
      await until("a refused connection", async () => log.includes("reconnecting"));
      pgCtl(dir, "start");
      await until("the stream", async () => log.includes("READY"));

      await until("the slot to be dropped", async () => {
        exec("SELECT pg_terminate_backend(active_pid) FROM pg_replication_slots");
        exec("SELECT pg_drop_replication_slot('s')");
        return true;
      });
      exec("INSERT INTO t VALUES (2, 'Missed')");
      exec("SELECT pg_create_logical_replication_slot('s', 'pgoutput')");
      await until("the follower to stop", async () => follower?.exitCode !== null);
      expect(follower.exitCode).not.toBe(0);
      expect(log).toContain("changes were missed");

      // Starting again with the saved position must not hide the gap either.
      const again = spawnSync(
        path.join(path.dirname(BIN), "talonsearch-pg-cdc"),
        [
          ...["--url", url, "--slot", "s", "--publication", "p", "--mapping", mapping],
          ...["--index-dir", path.join(tmpDir, "follower-index")],
        ],
        { encoding: "utf8", timeout: 10_000 },
      );
      expect(again.stderr).toContain("changes were missed");
    } finally {
      follower?.kill("SIGKILL");
      pgCtl(dir, "-m", "immediate", "stop");
    }
  }, 60_000);
});
