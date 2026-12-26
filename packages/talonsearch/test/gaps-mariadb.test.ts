// Rare cases of following MariaDB, in which a change could be skipped or a deleted row stay.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { freePort, project, tmpDir, until } from "./cli.ts";
import { documents, openLink, start } from "./link.ts";
import { MARIADB_DIR, startMariaDb, type MariaDb } from "./mariadb.ts";

describe.skipIf(!MARIADB_DIR)("MariaDB, rare cases", () => {
  let db: MariaDb;
  let port = 0;
  beforeAll(async () => {
    port = await freePort();
    db = await startMariaDb(path.join(tmpDir, "gaps-db"), port);
  }, 60_000);
  afterAll(() => db.process.kill("SIGKILL"));

  /** Arguments of the follower for tables that each have the columns `id` and `title`. */
  const follower = (dir: string, url: string, ...tables: string[]): string[] => {
    const mapping = tables.map((table) => ({
      ...{ schema: "shop", table, id_col: "id", title_col: "title", index_dir: table },
    }));
    fs.writeFileSync(path.join(dir, "mapping.json"), JSON.stringify(mapping));
    return ["--url", url, "--mapping", "mapping.json", "--index-dir", "data", "--print-ready"];
  };
  const titles = (dir: string): unknown[] =>
    Object.values(documents(dir))
      .map((d) => d["title"])
      .toSorted();

  test("a disconnect before the first saved position skips nothing", async () => {
    db.exec("CREATE TABLE early (id int PRIMARY KEY, title text)");
    const front = await freePort();
    const link = await openLink(front, () => port);
    const dir = project("gaps-early");
    const args = follower(dir, db.url.replace(`:${port}`, `:${front}`), "early");
    const p = start("talonsearch-mysql-cdc", args, dir);
    try {
      await p.says("READY");
      link.to = () => 0;
      link.cut();
      await p.says("reconnecting");
      db.exec("INSERT INTO early VALUES (1, 'Meanwhile')");
      link.to = () => port;
      db.exec("INSERT INTO early VALUES (2, 'Later')");
      const index = path.join(dir, "data/early");
      await until("the later row", async () => titles(index).includes("Later"));
      expect(titles(index)).toEqual(["Later", "Meanwhile"]);
    } finally {
      await p.stop();
      link.close();
    }
  }, 30_000);
});
