// Follows PostgreSQL with `talonsearch serve`.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { TalonNativeIndex } from "../src/native-bun.ts";
import { freePort, project, tmpDir, until } from "./cli.ts";
import { databaseSuite } from "./follow.ts";
import { start } from "./link.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

if (PG_BIN) {
  let dir = "";
  databaseSuite(
    "PostgreSQL",
    async (d) => {
      dir = d;
      const port = await freePort();
      pgInit(dir, port);
      pgCtl(dir, "start");
      pgRun("createdb", ["-h", "127.0.0.1", "-p", String(port), "-U", "app", "shop"]);
      const url = `postgres://app@127.0.0.1:${port}/shop`;
      return { url, exec: (sql) => void pgRun("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]) };
    },
    () => pgCtl(dir, "-m", "immediate", "stop"),
  );
}

describe.skipIf(!PG_BIN)("PostgreSQL, a large value that a change leaves out", () => {
  let dir = "";
  let url = "";
  const exec = (sql: string) => pgRun("psql", [url, "-qv", "ON_ERROR_STOP=1", "-c", sql]);
  beforeAll(async () => {
    dir = path.join(tmpDir, "db-large");
    const port = await freePort();
    // With this setting a backslash in a plain literal starts an escape. PostgreSQL 19 has only "on".
    const version = Number(/ (\d+)/.exec(pgRun("postgres", ["--version"]))?.[1]);
    const escapes = version < 19 ? "standard_conforming_strings=off\n" : "";
    pgInit(dir, port, `log_connections=on\nlog_line_prefix='%a|'\n${escapes}`);
    pgCtl(dir, "start");
    url = `postgres://app@127.0.0.1:${port}/postgres`;
  }, 60_000);
  afterAll(() => pgCtl(dir, "-m", "immediate", "stop"));

  /** Two columns make the body, so that the index cannot give the part that a change leaves out. */
  const serve = (table: string, more: object = {}) => {
    const source = { url: "$DATABASE_URL", table, slot: table, publication: table };
    const fields = { title: "title", body: ["intro", "body"] };
    const at = project(`db-large-${table}`, {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: { [table]: { ...more, fields, source } },
    });
    return {
      index: path.join(at, "talonsearch-data", table),
      program: start("talonsearch", ["serve"], at, url),
    };
  };

  test("is read over one connection for many rows", async () => {
    exec("CREATE TABLE many (id int PRIMARY KEY, title text, intro text, body text)");
    exec("ALTER TABLE many ALTER body SET STORAGE EXTERNAL");
    exec(
      "INSERT INTO many SELECT g, 'old', 'before', repeat('filler ', 1000) || 'body' || g FROM generate_series(1, 200) g",
    );
    const { index, program } = serve("many");
    try {
      await program.says("following changes");
      const connections = (): number =>
        fs.readFileSync(`${dir}.log`, "utf8").match(/connection authorized/g)?.length ?? 0;
      const found = async (query: string, want: number): Promise<void> => {
        using reader = TalonNativeIndex.openReadOnlyLive(index);
        await until(
          () => `${want} of ${query}: ${program.log()}`,
          async () => reader.search(query, { need_exact_total: true }).total_hits === want,
        );
      };
      const before = connections();
      exec("UPDATE many SET title = 'renamed', intro = 'after'");
      await found("renamed", 200);
      await found("after", 200);
      await found("body77", 1);
      expect(connections() - before).toBeLessThan(10);
    } finally {
      await program.stop();
    }
  }, 60_000);

  test("is read from the right row for an ID with backslashes and quotes", async () => {
    exec("CREATE TABLE ids (id text PRIMARY KEY, title text, intro text, body text)");
    exec("ALTER TABLE ids ALTER body SET STORAGE EXTERNAL");
    // Dollar quotes leave backslashes alone.
    const ids = ["a\\tb", "a\tb", "a\\'b", "a'b", "a\\"];
    const rows = ids.map(
      (id, i) => `($q$${id}$q$, 'old', 'before', repeat('filler ', 1000) || 'body${i}')`,
    );
    exec(`INSERT INTO ids VALUES ${rows.join(", ")}`);
    const { index, program } = serve("ids", { id_type: "string" });
    try {
      await program.says("following changes");
      using reader = TalonNativeIndex.openReadOnlyLive<{ body: string }, string>(index);
      for (const [i, id] of ids.entries()) {
        exec(`UPDATE ids SET intro = 'after' WHERE id = $q$${id}$q$`);
        const body = await until(
          () => `${JSON.stringify(id)}: ${program.log()}`,
          async () => {
            const text = reader.getDoc(id)?.body;
            return text?.startsWith("after") && text;
          },
        );
        expect([id, body.split(" ").at(-1)]).toEqual([id, `body${i}`]);
      }
    } finally {
      await program.stop();
    }
  }, 60_000);
});
