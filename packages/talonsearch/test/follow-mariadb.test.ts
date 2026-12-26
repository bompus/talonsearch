// Follows MariaDB, when TALONSEARCH_TEST_MARIADB_DIR names an installation. Starts its own server.
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import path from "node:path";
import { freePort, until } from "./cli.ts";
import { databaseSuite } from "./follow.ts";

const MARIADB_DIR = process.env["TALONSEARCH_TEST_MARIADB_DIR"];

if (MARIADB_DIR) {
  let server: ChildProcess | null = null;
  databaseSuite(
    "MariaDB",
    async (dir) => {
      const port = await freePort();
      const sock = `${dir}.sock`;
      const install = spawnSync(
        path.join(MARIADB_DIR, "scripts/mariadb-install-db"),
        [
          "--no-defaults",
          `--basedir=${MARIADB_DIR}`,
          `--datadir=${dir}`,
          "--auth-root-authentication-method=normal",
        ],
        { encoding: "utf8" },
      );
      if (install.status !== 0) {
        throw new Error(install.stderr);
      }
      server = spawn(
        path.join(MARIADB_DIR, "bin/mariadbd"),
        [
          "--no-defaults",
          `--basedir=${MARIADB_DIR}`,
          `--datadir=${dir}`,
          `--port=${port}`,
          `--socket=${sock}`,
          "--bind-address=127.0.0.1",
          "--log-bin=bin",
          "--binlog-format=ROW",
          "--server-id=1",
        ],
        { stdio: "ignore" },
      );
      const sql = (text: string, db: string[] = ["shop"]) => {
        const r = spawnSync(
          path.join(MARIADB_DIR, "bin/mariadb"),
          ["--no-defaults", "-uroot", `--socket=${sock}`, ...db, "-e", text],
          { encoding: "utf8" },
        );
        if (r.status !== 0) {
          throw new Error(r.stderr);
        }
      };
      await until("mariadbd", async () => {
        sql(
          "CREATE DATABASE IF NOT EXISTS shop; CREATE USER IF NOT EXISTS app@'127.0.0.1' IDENTIFIED BY 'pw'; GRANT ALL ON *.* TO app@'127.0.0.1';",
          [],
        );
        return true;
      });
      return { url: `mysql://app:pw@127.0.0.1:${port}/shop?sslmode=disable`, exec: (t) => sql(t) };
    },
    () => server?.kill("SIGKILL"),
  );
}
