// Follows MySQL, when TALONSEARCH_TEST_MYSQL_DIR names an installation. Starts its own server.
import { freePort } from "./cli.ts";
import { databaseSuite } from "./follow.ts";
import { MYSQL_DIR, startMySql, type MariaDb } from "./mariadb.ts";

if (MYSQL_DIR) {
  let db: MariaDb | undefined;
  databaseSuite(
    "MySQL",
    async (dir) => (db = await startMySql(dir, await freePort())),
    () => db?.process.kill("SIGKILL"),
  );
}
