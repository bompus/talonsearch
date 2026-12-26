// Follows PostgreSQL with `talonsearch serve` and with `talonsearch-pg-cdc`.
import { describe, expect, test } from "bun:test";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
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
