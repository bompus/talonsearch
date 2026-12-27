// Throwaway MariaDB and MySQL servers. The tests that need one run when TALONSEARCH_TEST_MARIADB_DIR or
// TALONSEARCH_TEST_MYSQL_DIR names an installation. TALONSEARCH_TEST_MYSQL_LIBS names a folder with
// libraries that MySQL does not find by itself.
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { until } from "./cli.ts";

export const MARIADB_DIR = process.env["TALONSEARCH_TEST_MARIADB_DIR"];
export const MYSQL_DIR = process.env["TALONSEARCH_TEST_MYSQL_DIR"];

export interface MariaDb {
  url: string;
  exec(sql: string): void;
  process: ChildProcess;
}

/** Starts a server with the database `shop` and the user `app`. The caller kills it. */
export async function startMariaDb(dir: string, port: number, serverId = 1): Promise<MariaDb> {
  const home = MARIADB_DIR ?? "";
  // Its own folder for temporary tables, as a server that starts deletes those of others there.
  const temporary = `${dir}.tmp`;
  fs.mkdirSync(temporary);
  const place = [
    ...["--no-defaults", `--basedir=${home}`],
    ...[`--datadir=${dir}`, `--tmpdir=${temporary}`],
  ];
  const install = spawnSync(
    path.join(home, "scripts/mariadb-install-db"),
    [...place, "--auth-root-authentication-method=normal"],
    { encoding: "utf8" },
  );
  if (install.status !== 0) {
    throw new Error(install.stderr);
  }
  const sock = `${dir}.sock`;
  const server = spawn(
    path.join(home, "bin/mariadbd"),
    [
      ...place,
      `--port=${port}`,
      `--socket=${sock}`,
      "--bind-address=127.0.0.1",
      "--log-bin=bin",
      "--binlog-format=ROW",
      `--server-id=${serverId}`,
    ],
    { stdio: "ignore" },
  );
  const sql = (text: string, db: string[] = ["shop"]) => {
    const r = spawnSync(
      path.join(home, "bin/mariadb"),
      ["--no-defaults", "--comments", "-uroot", `--socket=${sock}`, ...db, "-e", text],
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
  return {
    url: `mysql://app:pw@127.0.0.1:${port}/shop?sslmode=disable`,
    exec: (text) => sql(text),
    process: server,
  };
}

/** Turns waiting for a standby, which there is none of, on or off. It begins after a commit is in the
 * binlog and before others see it. */
export function holdCommits(db: MariaDb, on: boolean): void {
  const isMySql = db.url.includes("no-verify");
  const [name, standby] = isMySql ? ["source", "replica"] : ["master", "slave"];
  if (isMySql && on) {
    db.exec("INSTALL PLUGIN rpl_semi_sync_source SONAME 'semisync_source.so'");
  }
  for (const setting of on
    ? ["wait_point = 'AFTER_SYNC'", "timeout = 60000", `wait_no_${standby} = 1`, "enabled = 1"]
    : ["enabled = 0"]) {
    db.exec(`SET GLOBAL rpl_semi_sync_${name}_${setting}`);
  }
}

/** The same with MySQL 8.4 or later. Without `gtids`, as MySQL is unless told otherwise. */
export async function startMySql(dir: string, port: number, gtids = false): Promise<MariaDb> {
  const home = MYSQL_DIR ?? "";
  const env = { ...process.env, LD_LIBRARY_PATH: process.env["TALONSEARCH_TEST_MYSQL_LIBS"] ?? "" };
  const place = ["--no-defaults", `--basedir=${home}`, `--datadir=${dir}`];
  const install = spawnSync(path.join(home, "bin/mysqld"), [...place, "--initialize-insecure"], {
    encoding: "utf8",
    env,
  });
  if (install.status !== 0) {
    throw new Error(install.stderr);
  }
  const sock = `${dir}.sock`;
  const server = spawn(
    path.join(home, "bin/mysqld"),
    [
      ...place,
      ...[`--port=${port}`, `--socket=${sock}`, "--bind-address=127.0.0.1", "--mysqlx=OFF"],
      ...["--log-bin=bin", "--server-id=1"],
      ...(gtids ? ["--gtid-mode=ON", "--enforce-gtid-consistency=ON"] : []),
    ],
    { stdio: ["ignore", "ignore", fs.openSync(`${dir}.log`, "w")], env },
  );
  const sql = (text: string, db: string[] = ["shop"]) => {
    const r = spawnSync(
      path.join(home, "bin/mysql"),
      ["--no-defaults", "--comments", "-uroot", `--socket=${sock}`, ...db, "-e", text],
      { encoding: "utf8", env },
    );
    if (r.status !== 0) {
      throw new Error(r.stderr);
    }
  };
  const said = () => fs.readFileSync(`${dir}.log`, "utf8").slice(-1500);
  // Longer than others need, as it starts with much to write.
  const isUp = async (): Promise<boolean> => {
    sql(
      "CREATE DATABASE IF NOT EXISTS shop; CREATE USER IF NOT EXISTS app@'127.0.0.1' IDENTIFIED BY 'pw'; GRANT ALL ON *.* TO app@'127.0.0.1';",
      [],
    );
    return true;
  };
  await until(() => `mysqld: ${said()}`, isUp, 60);
  return {
    url: `mysql://app:pw@127.0.0.1:${port}/shop?sslmode=no-verify`,
    exec: (text) => sql(text),
    process: server,
  };
}
