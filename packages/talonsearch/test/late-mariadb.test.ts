// See late-commits.ts.
import { lateCommits } from "./late-commits.ts";
import { MARIADB_DIR, startMariaDb } from "./mariadb.ts";

if (MARIADB_DIR) {
  lateCommits("MariaDB", startMariaDb);
}
