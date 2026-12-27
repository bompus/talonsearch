// See tables.ts.
import { expect, test } from "bun:test";
import path from "node:path";
import { freePort, project, run, tmpDir } from "./cli.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";
import { tablesSuite } from "./tables.ts";

if (PG_BIN) {
  let dir = "";
  tablesSuite(
    "PostgreSQL",
    async () => {
      dir = path.join(tmpDir, "tables-pg");
      const port = await freePort();
      pgInit(dir, port);
      pgCtl(dir, "start");
      const url = `postgres://app@127.0.0.1:${port}/postgres`;
      const exec = (sql: string): void =>
        void pgRun("psql", [url, "-qAtv", "ON_ERROR_STOP=1", "-c", sql]);
      return {
        url,
        exec,
        async hold(on) {
          exec(`ALTER SYSTEM SET synchronous_standby_names = '${on ? "none" : ""}'`);
          exec("SELECT pg_reload_conf()");
          await Bun.sleep(300);
        },
      };
    },
    () => pgCtl(dir, "-m", "immediate", "stop"),
  );

  test("a publication that leaves out changes is refused", async () => {
    const own = path.join(tmpDir, "tables-publication");
    const port = await freePort();
    pgInit(own, port);
    pgCtl(own, "start");
    try {
      const url = `postgres://app@127.0.0.1:${port}/postgres`;
      const exec = (sql: string) => pgRun("psql", [url, "-qAtv", "ON_ERROR_STOP=1", "-c", sql]);
      exec("CREATE TABLE t (id int PRIMARY KEY, title text); INSERT INTO t VALUES (1, 'One')");
      const query = "SELECT id, title FROM t";
      const dir = project("tables-publication-index", {
        indexes: { t: { source: { url: "$DATABASE_URL", query, follow: { t: "id" } } } },
      });
      for (const [made, why] of [
        [
          "TABLE t WITH (publish = 'insert, update')",
          "SET (publish = 'insert, update, delete, truncate')",
        ],
        ["TABLE t WHERE (id > 5)", "only some rows of public.t"],
      ] as const) {
        exec(`CREATE PUBLICATION talonsearch FOR ${made}`);
        for (const command of ["check", "serve"]) {
          const r = run(dir, [command], { DATABASE_URL: url });
          expect([r.code, r.out + r.err]).toEqual([1, expect.stringContaining(why)]);
        }
        exec("DROP PUBLICATION talonsearch");
      }
    } finally {
      pgCtl(own, "-m", "immediate", "stop");
    }
  }, 60_000);
}
