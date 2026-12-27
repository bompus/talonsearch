// A PostgreSQL primary and its standbys, with changes that go on.
import fs from "node:fs";
import path from "node:path";
import { freePort, project, tmpDir, until } from "./cli.ts";
import { documents, type Program } from "./link.ts";
import { pgCtl, pgInit, pgRun } from "./postgres.ts";

const started: string[] = [];
/** Ends every server that was started here. */
export const stopServers = (): void =>
  started.forEach((dir) => pgCtl(dir, "-m", "immediate", "stop"));
export const server = async (dir: string, port: number) => {
  started.push(dir);
  pgCtl(dir, "start");
  const url = `postgres://app@127.0.0.1:${port}/postgres`;
  return {
    ...{ dir, port, url },
    exec: (sql: string) => pgRun("psql", [url, "-qAtv", "ON_ERROR_STOP=1", "-c", sql]),
  };
};
export const primary = async (name: string, at?: number) => {
  const dir = path.join(tmpDir, `cluster-${name}`);
  const port = at ?? (await freePort());
  pgInit(dir, port, "hot_standby_feedback=on\nwal_keep_size=256MB\nsync_replication_slots=on\n");
  const a = await server(dir, port);
  a.exec("CREATE TABLE t (id int PRIMARY KEY, title text); CREATE TABLE other (n int)");
  a.exec("INSERT INTO t VALUES (0, 'first'); INSERT INTO other VALUES (0)");
  return a;
};
export type Server = Awaited<ReturnType<typeof server>>;
/** Adds a standby, which has the slot of `serve` once that follows. */
export const standby = async (a: Server, name = "standby", settings = "") => {
  const dir = `${a.dir}-${name}`;
  const port = await freePort();
  const from = `host=127.0.0.1 port=${a.port} user=app dbname=postgres`;
  pgRun("pg_basebackup", ["-D", dir, "-d", from, "-R", "-C", "-S", name, "-c", "fast"]);
  fs.appendFileSync(path.join(dir, "postgresql.conf"), `port=${port}\n${settings}`);
  const b = await server(dir, port);
  const hasSlot = async (): Promise<boolean> => {
    a.exec("SELECT pg_log_standby_snapshot()");
    b.exec("SELECT pg_reload_conf()");
    const slots = "SELECT count(*) FROM pg_replication_slots WHERE synced AND NOT temporary";
    return b.exec(slots) === "1";
  };
  return { ...b, hasSlot };
};
export const served = (name: string): string =>
  project(`cluster-${name}`, {
    ...{ http: "none", http_unix: "s.sock" },
    indexes: { t: { source: { url: "$DATABASE_URL", table: "t" } } },
  });
export const rowsOf = (db: Server) =>
  Object.fromEntries(
    db
      .exec("SELECT id || ' ' || title FROM t ORDER BY id")
      .split("\n")
      .filter(Boolean)
      .map((line) => line.split(" ")),
  );
export const rowsIn = (dir: string) =>
  Object.fromEntries(
    Object.entries(documents(path.join(dir, "talonsearch-data/t"))).map(([id, d]) => [
      id,
      d["title"],
    ]),
  );
/** Changes rows until `end` is called: single ones, 200 at once, and another table. */
export const storm = (db: Server) => {
  const sql = new Bun.SQL(db.url, { max: 3 });
  let isOver = false;
  let n = 0;
  const write = async (): Promise<void> => {
    while (!isOver) {
      // Less than the follower can do on a busy machine.
      await Bun.sleep(4);
      const id = 1 + Math.floor(Math.random() * 300);
      const kind = ++n % 10;
      const put = `ON CONFLICT (id) DO UPDATE SET title = EXCLUDED.title`;
      await sql.unsafe(
        kind === 0
          ? `INSERT INTO t SELECT g, 'v${n}' FROM generate_series(${id}, ${id + 199}) g ORDER BY g ${put}`
          : kind < 3
            ? `DELETE FROM t WHERE id = ${id}`
            : kind < 5
              ? "UPDATE other SET n = n + 1"
              : `INSERT INTO t VALUES (${id}, 'v${n}') ${put}`,
      );
    }
  };
  // Two transactions may lock the same rows in another order, or lose their server.
  const again = async (): Promise<void> => {
    while (!isOver) {
      await write().catch(() => Bun.sleep(5));
    }
  };
  const writers = [again(), again(), again()];
  return async () => {
    isOver = true;
    await Promise.all(writers);
    await sql.close({ timeout: 0 });
  };
};
export const kill = async (p: Program): Promise<void> => {
  p.process.kill("SIGKILL");
  await until("the end", async () => (p.process.exitCode ?? p.process.signalCode) !== null);
};
