// See tables.ts.
import { expect, test } from "bun:test";
import path from "node:path";
import { freePort, project, run, tmpDir, until } from "./cli.ts";
import { holdCommits, MARIADB_DIR, startMariaDb, type MariaDb } from "./mariadb.ts";
import { tablesSuite } from "./tables.ts";

if (MARIADB_DIR) {
  let db: MariaDb | undefined;
  tablesSuite(
    "MariaDB",
    async () => {
      const started = await startMariaDb(path.join(tmpDir, "tables-db"), await freePort());
      db = started;
      return { ...started, hold: async (on) => holdCommits(started, on) };
    },
    () => db?.process.kill("SIGKILL"),
  );

  test("a replica whose binlog lacks the changes is refused, whatever the login may see", async () => {
    const ports = [await freePort(), await freePort()];
    const servers = await Promise.all(
      ports.map((port, i) => startMariaDb(path.join(tmpDir, `tables-pair-${i}`), port, i + 1)),
    );
    const [source, replica] = servers as [MariaDb, MariaDb];
    try {
      source.exec(`CREATE TABLE t (id int PRIMARY KEY, title text); INSERT INTO t VALUES (1, 'One');
        CREATE USER search@'127.0.0.1' IDENTIFIED BY 'pw'; GRANT SELECT ON shop.* TO search@'127.0.0.1';
        GRANT REPLICATION SLAVE, REPLICATION CLIENT ON *.* TO search@'127.0.0.1'`);
      const query = "SELECT id, title FROM t";
      const dir = project("tables-pair-index", {
        indexes: { t: { source: { url: "$DATABASE_URL", query, follow: { t: "id" } } } },
      });
      const tableDir = project("tables-pair-plain", {
        indexes: { t: { source: { url: "$DATABASE_URL", table: "t" } } },
      });
      const check = (db: MariaDb, at = dir) =>
        run(at, ["check"], { DATABASE_URL: db.url.replace("app:", "search:") });
      const plain = check(source);
      expect(plain.code, plain.out + plain.err).toBe(0);
      const plainTable = check(source, tableDir);
      expect(plainTable.code, plainTable.out + plainTable.err).toBe(0);

      replica.exec(`CHANGE MASTER TO MASTER_HOST='127.0.0.1', MASTER_PORT=${ports[0]}, MASTER_USER='app',
        MASTER_PASSWORD='pw', MASTER_SSL=0, MASTER_USE_GTID=slave_pos; START SLAVE`);
      await until("the replica", async () => {
        replica.exec("SELECT 1 / 0 FROM t; SHOW GRANTS FOR search@'127.0.0.1'");
        return true;
      });
      const only = "binlog has only what is written here";
      for (const change of ["DO 1", "STOP SLAVE"]) {
        replica.exec(change);
        for (const at of [dir, tableDir]) {
          const r = check(replica, at);
          expect([r.code, r.out + r.err]).toEqual([1, expect.stringContaining(only)]);
          expect(r.out + r.err).toContain("GRANT SLAVE MONITOR");
        }
      }
      // One that became the server for the writes says so once the login may ask.
      replica.exec("RESET SLAVE ALL; GRANT SLAVE MONITOR ON *.* TO search@'127.0.0.1'");
      for (const at of [dir, tableDir]) {
        const alone = check(replica, at);
        expect(alone.code, alone.out + alone.err).toBe(0);
      }
      // A named multi-source channel (no default channel) must still be refused both running and stopped.
      replica.exec(`CHANGE MASTER 'ch1' TO MASTER_HOST='127.0.0.1', MASTER_PORT=${ports[0]}, MASTER_USER='app',
        MASTER_PASSWORD='pw', MASTER_SSL=0, MASTER_USE_GTID=slave_pos; START SLAVE 'ch1'`);
      for (const change of ["DO 1", "STOP SLAVE 'ch1'"]) {
        replica.exec(change);
        for (const at of [dir, tableDir]) {
          const r = check(replica, at);
          expect([r.code, r.out + r.err]).toEqual([1, expect.stringContaining(only)]);
        }
      }
      replica.exec("RESET SLAVE 'ch1' ALL");
      for (const at of [dir, tableDir]) {
        const cleared = check(replica, at);
        expect(cleared.code, cleared.out + cleared.err).toBe(0);
      }
    } finally {
      servers.forEach((s) => s.process.kill("SIGKILL"));
    }
  }, 120_000);
}
