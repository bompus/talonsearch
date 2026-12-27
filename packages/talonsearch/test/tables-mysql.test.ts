// See tables.ts.
import { expect, test } from "bun:test";
import path from "node:path";
import { freePort, project, run, tmpDir } from "./cli.ts";
import { holdCommits, MYSQL_DIR, startMySql, type MariaDb } from "./mariadb.ts";
import { tablesSuite } from "./tables.ts";

if (MYSQL_DIR) {
  let db: MariaDb | undefined;
  tablesSuite(
    "MySQL",
    async () => {
      const started = await startMySql(path.join(tmpDir, "tables-db"), await freePort(), true);
      db = started;
      return { ...started, hold: async (on) => holdCommits(started, on) };
    },
    () => db?.process.kill("SIGKILL"),
  );

  test("MySQL without GTIDs is refused, with the way out", async () => {
    const bare = await startMySql(path.join(tmpDir, "tables-bare"), await freePort());
    try {
      bare.exec("CREATE TABLE t (id int PRIMARY KEY, title text)");
      const query = "SELECT id, title FROM t";
      const dir = project("tables-bare-index", {
        indexes: { t: { source: { url: "$DATABASE_URL", query, follow: { t: "id" } } } },
      });
      for (const command of ["check", "serve"]) {
        const r = run(dir, [command], { DATABASE_URL: bare.url });
        expect(r.code).toBe(1);
        expect(r.out + r.err).toContain("set gtid_mode = ON");
      }
    } finally {
      bare.process.kill("SIGKILL");
    }
  }, 120_000);
}
