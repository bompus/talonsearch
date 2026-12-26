// See late-commits.ts.
import { lateCommits } from "./late-commits.ts";
import { MYSQL_DIR, startMySql } from "./mariadb.ts";

if (MYSQL_DIR) {
  lateCommits("MySQL with GTIDs", (dir, port) => startMySql(dir, port, true));
}
