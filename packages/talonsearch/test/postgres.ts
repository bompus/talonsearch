// Throwaway PostgreSQL servers. The tests that need one run when TALONSEARCH_TEST_PG_BIN names an
// installation or Debian's packages put version 17 or later in /usr/lib/postgresql.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

export const PG_BIN = process.env["TALONSEARCH_TEST_PG_BIN"] ?? debianPgBin();

/** The newest server Debian's or Ubuntu's packages installed; the failover tests need version 17. */
function debianPgBin(): string | undefined {
  const base = "/usr/lib/postgresql";
  if (!fs.existsSync(base)) {
    return undefined;
  }
  return fs
    .readdirSync(base)
    .filter((version) => Number(version) >= 17)
    .toSorted((a, b) => Number(b) - Number(a))
    .map((version) => path.join(base, version, "bin"))
    .find((dir) => fs.existsSync(path.join(dir, "initdb")));
}

if (!PG_BIN) {
  const notice = "PostgreSQL tests (no PostgreSQL 17 or later; set TALONSEARCH_TEST_PG_BIN)";
  if (process.env["CI"] === "true") {
    throw new Error(`cannot run the ${notice}`);
  }
  console.warn(`SKIPPED: ${notice}`);
}

/** Runs one of PostgreSQL's programs and returns what it printed. */
export function pgRun(name: string, args: string[]): string {
  const r = spawnSync(path.join(PG_BIN ?? "", name), args, { encoding: "utf8" });
  if (r.status !== 0) {
    throw new Error(`${name}: ${r.stderr}`);
  }
  return r.stdout.trim();
}

/** Makes a throwaway PostgreSQL server in `dir`, not started yet. */
export function pgInit(dir: string, port: number, settings = ""): void {
  pgRun("initdb", ["-D", dir, "-U", "app", "--auth=trust", "--encoding=UTF8", "--no-sync"]);
  fs.appendFileSync(
    path.join(dir, "postgresql.conf"),
    `listen_addresses='127.0.0.1'\nport=${port}\nunix_socket_directories=''\nwal_level=logical\nfsync=off\n${settings}`,
  );
}

export function pgCtl(dir: string, ...args: string[]): void {
  const all = ["-D", dir, "-l", `${dir}.log`, "-w", ...args];
  const r = spawnSync(path.join(PG_BIN ?? "", "pg_ctl"), all, { stdio: "ignore" });
  if (args[0] === "start" && r.status !== 0) {
    throw new Error(`pg_ctl start: ${fs.readFileSync(`${dir}.log`, "utf8").slice(-2000)}`);
  }
}
