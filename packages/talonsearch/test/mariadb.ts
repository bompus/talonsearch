// Throwaway MariaDB servers. The tests that need one run when TALONSEARCH_TEST_MARIADB_DIR names an
// installation.
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { until } from "./cli.ts";

export const MARIADB_DIR = process.env["TALONSEARCH_TEST_MARIADB_DIR"];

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
