// What `serve` only finds in its look at PostgreSQL once a minute. In a file of its own, to wait beside the others.
import { afterAll, describe, expect, test } from "bun:test";
import path from "node:path";
import { freePort, project, tmpDir, until } from "./cli.ts";
import { documents, start } from "./link.ts";
import { PG_BIN, pgCtl, pgInit, pgRun } from "./postgres.ts";

describe.skipIf(!PG_BIN)("PostgreSQL, once a minute", () => {
  const server = path.join(tmpDir, "looks");
  afterAll(() => pgCtl(server, "-m", "immediate", "stop"));

  test("a replaced table and one that left the publication are found without a change", async () => {
    const port = await freePort();
    pgInit(server, port);
    pgCtl(server, "start");
    const url = `postgres://app@127.0.0.1:${port}/postgres`;
    const exec = (sql: string) => pgRun("psql", [url, "-qAtv", "ON_ERROR_STOP=1", "-c", sql]);
    for (const table of ["swapped", "removed", "sibling"]) {
      exec(`CREATE TABLE ${table} (id int PRIMARY KEY, title text);
        INSERT INTO ${table} VALUES (1, 'Gone'), (2, 'Stays')`);
    }
    exec("CREATE PUBLICATION everything FOR ALL TABLES");
    exec("CREATE PUBLICATION listed FOR TABLE removed, sibling");
    const source = (table: string, publication: string) => ({
      source: { url: "$DATABASE_URL", table, publication, slot: publication },
    });
    const dir = project("looks", {
      ...{ http: "none", http_unix: "s.sock" },
      indexes: {
        swapped: source("swapped", "everything"),
        removed: source("removed", "listed"),
        sibling: source("sibling", "listed"),
      },
    });
    const titles = (index: string): string =>
      Object.values(documents(path.join(dir, "talonsearch-data", index)))
        .map((d) => d["title"])
        .toSorted()
        .join();
    const p = start("talonsearch", ["serve"], dir, url, { TALONSEARCH_PG_LOOK_MS: "500" });
    const has = (index: string, wanted: string): Promise<boolean> =>
      until(p.log, async () => titles(index) === wanted, 90);
    try {
      await p.says("following changes for swapped");
      await p.says("following changes for removed");
      exec("DROP TABLE swapped; CREATE TABLE swapped (id int PRIMARY KEY, title text)");
      exec("ALTER PUBLICATION listed DROP TABLE removed; DELETE FROM removed WHERE id = 1");
      exec("INSERT INTO sibling VALUES (3, 'Then')");
      await has("sibling", "Gone,Stays,Then");
      // Another server puts it back before this one tries again.
      const left = "public.removed is not in listed any more";
      await until(p.log, async () => p.log().includes(left), 90);
      exec("ALTER PUBLICATION listed ADD TABLE removed");
      await has("removed", "Stays");
      await has("swapped", "");
      expect(p.process.exitCode).toBeNull();
    } finally {
      await p.stop();
    }
  }, 150_000);
});
