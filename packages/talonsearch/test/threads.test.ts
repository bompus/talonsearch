// The threads of `serve`, which come with the requests and end after them.
import { expect, test } from "bun:test";
import fs from "node:fs";
import { TalonHttpClient } from "../src/http.ts";
import { freePort, project, until } from "./cli.ts";
import { start } from "./link.ts";

test.skipIf(process.platform !== "linux")(
  "threads come with the requests, and end after them",
  async () => {
    const port = await freePort();
    const dir = project("threads", { http: `127.0.0.1:${port}`, indexes: { docs: {} } });
    const p = start("talonsearch", ["serve"], dir);
    const threads = (): number => fs.readdirSync(`/proc/${p.process.pid}/task`).length;
    try {
      await p.says("READY");
      const atRest = threads();
      expect(atRest).toBeLessThanOrEqual(10);
      const client = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${port}` });
      await client.upsert("docs", [{ id: 1, title: "One" }]);
      const ask = async (): Promise<number> => (await client.search("docs", "one")).total_hits;
      // More at once than there can be threads.
      const answers = await Promise.all(Array.from({ length: 200 }, ask));
      expect(answers).toEqual(answers.map(() => 1));
      expect(threads()).toBeGreaterThan(atRest);
      await until(
        () => `${threads()} threads`,
        async () => threads() <= atRest,
        25,
      );
      expect(await ask()).toBe(1);
    } finally {
      await p.stop();
    }
  },
  60_000,
);
