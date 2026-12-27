// Copies of an index on another server, with real processes and a network that fails.
import { afterAll, beforeAll, expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonNativeIndex } from "../src/native-bun.ts";
import { BIN, docs, endPair, pair, same, SECRET, until, type Pair, type Server } from "./copies.ts";

let tmp = "";
beforeAll(() => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "talon_copies_"));
});
afterAll(() => {
  fs.rmSync(tmp, { recursive: true, force: true });
});

/** Runs `body` with a leader that has two segments, deletions and a log, and with a copy. */
async function withPair(name: string, body: (p: Pair) => Promise<void>) {
  const p = await pair(path.join(tmp, name));
  try {
    await p.leader.start();
    await p.leader.call("POST", "/indexes/docs");
    await p.leader.segment("docs", docs(1, 200, 1));
    await p.leader.segment("docs", docs(150, 300, 2));
    await p.leader.call("DELETE", "/indexes/docs/documents", { ids: [5, 6, 160] });
    await p.leader.call("POST", "/indexes/docs/documents", docs(290, 310, 3));
    await body(p);
  } finally {
    await endPair(p);
  }
}

const health = async (p: Pair) => (await p.copy.call("GET", "/health")).copies?.[0];

test("a copy follows writes, answers alone and refuses writes", async () => {
  await withPair("basic", async (p) => {
    const { leader, copy } = p;
    await copy.start();
    await same(p);
    for (let round = 4; round < 10; round++) {
      await leader.call(
        "POST",
        "/indexes/docs/documents",
        docs(round * 10, round * 10 + 30, round),
      );
      await leader.call("DELETE", `/indexes/docs/documents/${round * 7}`);
      if (round % 3 === 0) {
        await leader.call("POST", `/indexes/docs/${round === 6 ? "flush" : "compact"}`);
      }
      await same(p);
    }
    // An index that is new at the leader comes too.
    await leader.call("POST", "/indexes/more", { schema: { stemmer: "none" } });
    await leader.call("POST", "/indexes/more/documents", docs(1, 9, 1));
    await same(p, "more", 20);

    const refused = { ok: false, code: "read_only", leader: p.network.url };
    for (const [method, route, body] of [
      ["POST", "/indexes/docs/documents", docs(1, 2, 1)],
      ["PUT", "/indexes/docs/documents", []],
      ["PATCH", "/indexes/docs/documents/1", { title: "x" }],
      ["DELETE", "/indexes/docs/documents/1", undefined],
      ["POST", "/indexes/docs/sync", undefined],
      ["POST", "/indexes/docs/compact", undefined],
      ["POST", "/indexes/docs/persist", undefined],
      ["POST", "/indexes/none", undefined],
      ["DELETE", "/indexes/docs", undefined],
    ] as const) {
      expect(await copy.call(method, route, body)).toMatchObject(refused);
    }
    // A process beside the copy reads it like any index.
    const beside = TalonNativeIndex.openReadOnlyLive(path.join(copy.dir, "docs"));
    expect(beside.search("round9", { need_exact_total: true }).total_hits).toBeGreaterThan(0);
    beside.close();

    const wanted = await leader.content("docs", 400);
    await leader.stop();
    expect(await copy.content("docs", 400)).toBe(wanted);
    await until("the copy says so", async () => (await health(p)).problem !== undefined);
    await copy.stop();
    await copy.start();
    expect(await copy.content("docs", 400)).toBe(wanted);
    expect(await copy.call("GET", "/health")).toMatchObject({
      role: "copy",
      leader: p.network.url,
      copies: [{ index: "docs", behind_seconds: null }, { index: "more" }],
    });
    await leader.start();
    await leader.call("POST", "/indexes/docs/documents", docs(1, 20, 11));
    await same(p);
    await until("nothing is wrong", async () => {
      const h = await health(p);
      return h.problem === undefined && h.behind_seconds < 2;
    });
    const metrics = await (await fetch(`${copy.url}/metrics`)).text();
    expect(metrics).toMatch(/talonsearch_copy_behind_seconds\{index="docs"\} [0-9.]+\n/);
    expect(metrics).toMatch(/talonsearch_copy_failures_total\{index="docs"\} [1-9]/);
    expect((await leader.call("GET", "/health")).role).toBe("leader");
    expect(await (await fetch(`${leader.url}/metrics`)).text()).toContain(
      'talonsearch_copies{index="docs"} 1',
    );
  });
}, 60_000);

test("a network that fails at any request costs only time", async () => {
  await withPair("network", async (p) => {
    const { leader, copy, network } = p;
    // Each request fails once.
    const failed = new Set<string>();
    network.rule = (request) => {
      const what = request.replace(/copy=\d+|log=\d+|generation=\d+/g, "");
      if (failed.has(what) || what.includes("wait=1")) {
        return undefined;
      }
      failed.add(what);
      return failed.size % 2 ? "cut" : "half";
    };
    await copy.start();
    await same(p, "docs", 400, 60);
    expect(failed.size).toBeGreaterThan(20);
    network.rule = () => undefined;
    // Then an answer that never comes, while there is something new.
    let muted = 0;
    network.rule = (request) => (request.includes("/log") && muted++ < 1 ? "mute" : undefined);
    await until("it is muted", async () => muted > 0);
    const old = await copy.content("docs", 400);
    await leader.call("POST", "/indexes/docs/documents", docs(1, 50, 4));
    expect(await copy.content("docs", 400)).toBe(old);
    await same(p);
  });
}, 90_000);

test("a copy goes on when nobody reads what it logs", async () => {
  await withPair("log", async (p) => {
    const { leader, copy, network } = p;
    await copy.start();
    await same(p);
    copy.proc?.stderr?.destroy();
    network.rule = () => "cut";
    network.cut();
    await until("the copy has a problem", async () => (await health(p)).problem !== undefined);
    await Bun.sleep(300);
    network.rule = () => undefined;
    await leader.call("POST", "/indexes/docs/documents", docs(1, 20, 11));
    await same(p);
    await leader.call("POST", "/indexes/later");
    await leader.call("POST", "/indexes/later/documents", docs(1, 9, 1));
    await same(p, "later", 20);
  });
}, 60_000);

test("the leader loses its last writes, is built again, or gets other settings", async () => {
  await withPair("again", async (p) => {
    const { leader, copy } = p;
    await copy.start();
    await same(p);
    const log = path.join(leader.dir, "docs/l0.wal");
    const short = fs.statSync(log).size;
    await leader.call("POST", "/indexes/docs/documents", docs(1, 40, 4));
    await same(p);
    // As after a power cut, and with new writes that make it as long as before.
    await leader.stop();
    fs.truncateSync(log, short);
    await leader.start();
    await leader.call("POST", "/indexes/docs/documents", docs(41, 80, 4));
    await same(p);

    // The same names, generations and sizes, but other documents.
    for (const round of [7, 8]) {
      await leader.call("DELETE", "/indexes/docs");
      await leader.call("POST", "/indexes/docs");
      await leader.segment("docs", docs(1, 100, round));
      await same(p);
    }
    // Searches go on until the copy with the new settings is whole.
    let missed = "";
    const searches = setInterval(() => {
      copy.call("GET", "/indexes/docs/search?q=mug").then(
        (r) => (missed ||= r.hits ? "" : JSON.stringify(r)),
        (e: unknown) => (missed ||= String(e)),
      );
    }, 5);
    await leader.call("DELETE", "/indexes/docs");
    const schema = { stemmer: "none", stored: ["color"] };
    await leader.call("POST", "/indexes/docs", { schema });
    await leader.call("POST", "/indexes/docs/documents", [{ ...docs(1, 2, 1)[0], color: "red" }]);
    await same(p);
    clearInterval(searches);
    expect(missed).toBe("");
    expect((await copy.call("GET", "/indexes/docs/stats")).schema.stemmer).toBe("none");
    expect(fs.readdirSync(copy.dir)).toEqual(["docs"]);

    // An index that is gone at the leader stays: the leader may only have lost its disk.
    const last = await copy.content("docs", 400);
    await leader.call("DELETE", "/indexes/docs");
    await until("the copy says so", async () => (await health(p)).problem?.includes("no index"));
    expect(await copy.content("docs", 400)).toBe(last);
  });
}, 60_000);

test("only a server with the secret can copy, and it takes nothing that is wrong", async () => {
  await withPair("secret", async (p) => {
    const { leader, copy, network } = p;
    const ask = (route: string, secret?: string) =>
      fetch(leader.url + route, secret ? { headers: { authorization: `Bearer ${secret}` } } : {});
    for (const route of ["/cluster/indexes", "/cluster/indexes/docs/state?copy=1", "/cluster/x"]) {
      for (const secret of [undefined, "the-secret-of-these-test", `${SECRET}s`]) {
        const res = await ask(route, secret);
        expect(res.status).toBe(401);
        expect(await res.text()).not.toContain("docs");
      }
    }
    expect(await (await ask("/cluster/indexes", SECRET)).json()).toMatchObject({
      indexes: ["docs"],
    });
    for (const name of [
      "writer.lock",
      "manifest.json",
      "../docs/schema.json",
      "seg_2/../schema.json",
    ]) {
      const res = await ask(`/cluster/indexes/docs/file?copy=1&name=${name}`, SECRET);
      expect(res.status).toBe(410);
    }

    // Every file arrives with one wrong byte once.
    const damaged = new Set<string>();
    network.tamper = (request, answer) => {
      const name = /name=([^&]+)/.exec(request)?.[1];
      const body = answer.indexOf("\r\n\r\n") + 4;
      if (name && !damaged.has(name) && body > 3 && answer.length > body) {
        damaged.add(name);
        const last = answer.length - 1;
        answer[last] = (answer[last] ?? 0) ^ 1;
      }
      return answer;
    };
    await copy.start();
    await same(p, "docs", 400, 60);
    expect(damaged.size).toBeGreaterThan(20);

    // More of the log than the leader says there is.
    let more = 0;
    network.tamper = (request, answer) => {
      const text = answer.toString("latin1");
      if (!request.includes("/log") || !text.includes("Content-Length: 32\r\n") || more++ > 0) {
        return answer;
      }
      const longer = text.replace("Content-Length: 32\r\n", "Content-Length: 82\r\n");
      return Buffer.from(longer + "x".repeat(50), "latin1");
    };
    await until("the copy says so", async () => copy.log.includes("more log than it has"));
    network.tamper = undefined;
    await leader.call("POST", "/indexes/docs/documents", docs(3, 9, 7));
    await same(p);

    // A file that has gone bad on the disk of the copy comes again when that starts.
    await copy.stop();
    const manifest = path.join(copy.dir, "docs/manifest.json");
    const segment = () => JSON.parse(fs.readFileSync(manifest, "utf8")).segments[0].name;
    const bad = segment();
    const file = path.join(copy.dir, "docs", bad, "docstore.bin");
    const raw = fs.readFileSync(file);
    raw[40] = (raw[40] ?? 0) ^ 1;
    fs.writeFileSync(file, raw);
    await copy.start();
    await until("the segment is another", async () => segment() !== bad);
    await same(p);

    // Another version, which would mean other files. The answer has to stay as long as it is.
    const old = await copy.content("docs", 400);
    network.tamper = (request, answer) =>
      request.includes("/state")
        ? Buffer.from(
            `${answer}`.replace(/"format":\d+,"version":"0/, (was) => was.replace(/\d/g, "9")),
          )
        : answer;
    await leader.call("POST", "/indexes/docs/compact");
    await until("the copy says so", async () =>
      (await health(p)).problem?.includes("install the same version on both"),
    );
    expect(await copy.content("docs", 400)).toBe(old);
    network.tamper = undefined;
    await same(p);
    for (const text of [leader.log, copy.log, JSON.stringify(await copy.call("GET", "/health"))]) {
      expect(text).not.toContain(SECRET);
    }

    // A copy with another secret, and a leader without one.
    await copy.stop();
    copy.env["TALONSEARCH_CLUSTER_SECRET"] = `${SECRET}-other`;
    await copy.start();
    await until("the copy says so", async () =>
      (await health(p)).problem?.includes("another secret"),
    );
    await leader.stop();
    leader.env["TALONSEARCH_CLUSTER_SECRET"] = "";
    await leader.start();
    expect((await ask("/cluster/indexes", SECRET)).status).toBe(404);
    expect(await leader.call("GET", "/health")).not.toHaveProperty("role");
    await until("the copy says so", async () =>
      (await health(p)).problem?.includes("does not let others copy"),
    );
  });
}, 90_000);

test("a copy started as the leader takes writes, and the old leader becomes its copy", async () => {
  await withPair("swapped", async (p) => {
    const { leader, copy } = p;
    await copy.start();
    await same(p);
    // Writes that reach the old leader only.
    p.network.cut();
    await copy.stop();
    await leader.call("POST", "/indexes/docs/documents", docs(1, 30, 8));
    await leader.stop();
    delete copy.env["TALONSEARCH_LEADER"];
    leader.env["TALONSEARCH_LEADER"] = copy.url;
    // As it is when a copy stops while one with new settings takes the place of the old one.
    fs.renameSync(path.join(copy.dir, "docs"), path.join(copy.dir, ".docs.copied"));
    await copy.start();
    await copy.call("POST", "/indexes/docs/documents", docs(200, 240, 9));
    await copy.call("POST", "/indexes/docs/compact");
    await leader.start();
    const swapped = { leader: copy, copy: leader, network: p.network };
    await same(swapped);
    await copy.call("POST", "/indexes/docs/documents", docs(1, 9, 10));
    await same(swapped);
    expect((await copy.call("GET", "/health")).role).toBe("leader");
  });
}, 30_000);

test("the command serves a leader and a copy from their files", async () => {
  const p = await pair(path.join(tmp, "command"));
  const bin = process.env["TALONSEARCH"] ?? path.resolve(BIN, "../talonsearch");
  const config = (dir: string, cluster: unknown, more: object) => {
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, "talonsearch.json"), JSON.stringify({ cluster, ...more }));
  };
  const secret = "$THE_SECRET";
  const env = { ...process.env, THE_SECRET: SECRET };
  const run = (cwd: string, ...args: string[]) =>
    spawnSync(bin, args, { cwd, env, encoding: "utf8" });
  const { leader, copy, network } = p;
  const at = (s: Server) => ({ http: `127.0.0.1:${s.port}`, data_dir: "data" });
  const notes = { fields: { title: "name" }, stemmer: "none" };
  config(leader.dir, { secret }, { ...at(leader), indexes: { notes } });
  // One that needs no `indexes`, then one whose settings are not the leader's.
  config(copy.dir, { secret, leader: network.url }, at(copy));
  for (const s of [leader, copy]) {
    s.proc = spawn(bin, ["serve"], { cwd: s.dir, env, stdio: "ignore" });
  }
  try {
    const write = () =>
      leader.call("POST", "/indexes/notes/documents", [{ id: 1, name: "mug round1" }]);
    await until("the leader answers", async () => (await write()).ok);
    await same(p, "notes", 3);
    expect(run(copy.dir, "search", "notes", "mug").stderr).toContain("no index");
    await copy.stop();
    config(
      copy.dir,
      { secret, leader: network.url },
      {
        ...at(copy),
        indexes: { notes: { ...notes, stemmer: "german" } },
      },
    );
    const refused = run(copy.dir, "import", "notes", "-");
    expect(refused.stderr).toContain(`run this on the leader, ${network.url}`);
    expect(refused.status).toBe(1);
    expect(run(copy.dir, "search", "notes", "mug").stdout).toContain('"total_hits": 1');
    copy.proc = spawn(bin, ["serve"], { cwd: copy.dir, env, stdio: "ignore" });
    await until("the copy says so", async () =>
      (await health(p)).problem?.includes("a different stemmer than the leader"),
    );
    // It becomes the leader, and had stopped while its copy was being replaced.
    await copy.stop();
    config(copy.dir, { secret }, { ...at(copy), indexes: { notes } });
    fs.renameSync(path.join(copy.dir, "data/notes"), path.join(copy.dir, "data/.notes.copied"));
    copy.proc = spawn(bin, ["serve"], { cwd: copy.dir, env, stdio: "ignore" });
    await until(
      "it has its documents",
      async () => (await copy.call("GET", "/indexes/notes/search?q=mug")).hits.length > 0,
    );
  } finally {
    await endPair(p);
  }
}, 30_000);

test("settings that cannot work are refused at the start, without the secret", () => {
  for (const [env, args, want] of [
    [{ TALONSEARCH_CLUSTER_SECRET: "hunter2" }, [], "at least 16"],
    [{ TALONSEARCH_LEADER: "http://127.0.0.1:1" }, [], "TALONSEARCH_CLUSTER_SECRET"],
    [{ TALONSEARCH_CLUSTER_SECRET: SECRET }, ["--leader", "https://a"], "private network"],
    [{ TALONSEARCH_CLUSTER_SECRET: SECRET }, ["--read-only-live"], "leave out either"],
    [{ TALONSEARCH_CLUSTER_SECRET: SECRET }, ["--help"], "TALONSEARCH_CLUSTER_SECRET"],
  ] as [Record<string, string>, string[], string][]) {
    const all = [...args, "--data-dir", path.join(tmp, "refused"), "--http", "127.0.0.1:0"];
    const r = spawnSync(BIN, all, {
      env: { ...process.env, ...env },
      encoding: "utf8",
      timeout: 5_000,
    });
    expect(r.stderr + r.stdout).toContain(want);
    expect(r.stderr + r.stdout).not.toContain("hunter2");
    expect(r.stderr + r.stdout).not.toContain(SECRET);
  }
});
