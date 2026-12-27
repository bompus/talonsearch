// See tables.ts.
import path from "node:path";
import { freePort, tmpDir } from "./cli.ts";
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
}
