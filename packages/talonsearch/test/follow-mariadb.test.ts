// Follows MariaDB, when TALONSEARCH_TEST_MARIADB_DIR names an installation. Starts its own server.
import { freePort } from "./cli.ts";
import { databaseSuite } from "./follow.ts";
import { MARIADB_DIR, startMariaDb, type MariaDb } from "./mariadb.ts";

if (MARIADB_DIR) {
  let db: MariaDb | undefined;
  databaseSuite(
    "MariaDB",
    async (dir) => (db = await startMariaDb(dir, await freePort())),
    () => db?.process.kill("SIGKILL"),
  );
}
