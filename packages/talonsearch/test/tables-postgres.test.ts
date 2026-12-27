// See tables.ts.
import path from "node:path";
import { freePort, tmpDir } from "./cli.ts";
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
}
