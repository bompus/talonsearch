// What `serve` does when nothing is asked: its threads end, and what is in memory goes to disk.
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

test("a kill while documents go to disk loses none", async () => {
  const port = await freePort();
  const dir = project("to-disk", { http: `127.0.0.1:${port}`, indexes: { docs: {} } });
  const client = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${port}` });
  for (let round = 1; round <= 12; round++) {
    const p = start("talonsearch", ["serve"], dir);
    try {
      await p.says("READY");
      const { total_hits } = await client.search("docs", "*", { need_exact_total: true });
      expect(total_hits).toBe((round - 1) * 1000);
      const from = round * 10_000;
      await client.upsert(
        "docs",
        Array.from({ length: 1000 }, (_, i) => ({ id: from + i, title: `Round ${round}` })),
      );
      // The same that the server does by itself after a quiet time. It takes some milliseconds.
      const url = `http://127.0.0.1:${port}/indexes/docs/flush`;
      void fetch(url, { method: "POST" }).catch(() => {});
      await Bun.sleep(round * 2);
      p.process.kill("SIGKILL");
      await until("the end", async () => (p.process.exitCode ?? p.process.signalCode) !== null);
    } finally {
      await p.stop();
    }
  }
}, 60_000);
