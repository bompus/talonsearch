// See tables.ts.
import { expect, test } from "bun:test";
import path from "node:path";
import { freePort, project, run, tmpDir, until } from "./cli.ts";
import { documents, start } from "./link.ts";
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
      const plain = project("tables-publication-table", {
        ...{ http: "none", http_unix: "s.sock" },
        indexes: { t: { source: { url: "$DATABASE_URL", table: "t" } } },
      });
      const dir = project("tables-publication-index", {
        indexes: { t: { source: { url: "$DATABASE_URL", query, follow: { t: "id" } } } },
      });
      exec(`CREATE TABLE p (id int PRIMARY KEY, title text) PARTITION BY RANGE (id);
        CREATE TABLE p_1 PARTITION OF p FOR VALUES FROM (0) TO (100)`);
      const partition = project("tables-publication-partition", {
        indexes: {
          t: {
            source: {
              url: "$DATABASE_URL",
              query: "SELECT id, title FROM p",
              follow: { p_1: "id" },
            },
          },
        },
      });
      for (const [made, why, of] of [
        [
          "TABLE t WITH (publish = 'insert, update')",
          "SET (publish = 'insert, update, delete, truncate')",
          dir,
        ],
        ["TABLE t WHERE (id > 5)", "only some rows of public.t", dir],
        // PostgreSQL then sends the changes of `p_1` as those of `p`.
        [
          "TABLE p WHERE (id > 5) WITH (publish_via_partition_root = true)",
          "changes of public.p_1, a partition",
          partition,
        ],
      ] as const) {
        exec(`CREATE PUBLICATION talonsearch FOR ${made}`);
        for (const command of ["check", "serve"]) {
          for (const one of of === dir ? [dir, plain] : [of]) {
            const r = run(one, [command], { DATABASE_URL: url });
            expect([r.code, r.out + r.err]).toEqual([1, expect.stringContaining(why)]);
          }
        }
        exec("DROP PUBLICATION talonsearch");
      }
      // What it left out while it was like that is read again.
      exec("CREATE PUBLICATION talonsearch FOR TABLE t");
      let p = start("talonsearch", ["serve"], plain, url);
      const count = () => Object.keys(documents(path.join(plain, "talonsearch-data/t"))).length;
      try {
        await p.says("following changes");
        expect(count()).toBe(1);
        await p.stop();
        exec("ALTER PUBLICATION talonsearch SET (publish = 'insert, update')");
        exec("DELETE FROM t");
        expect(run(plain, ["serve"], { DATABASE_URL: url }).code).toBe(1);
        exec("ALTER PUBLICATION talonsearch SET (publish = 'insert, update, delete, truncate')");
        p = start("talonsearch", ["serve"], plain, url);
        await until(p.log, async () => count() === 0);
      } finally {
        await p.stop();
      }
    } finally {
      pgCtl(own, "-m", "immediate", "stop");
    }
  }, 60_000);
}
