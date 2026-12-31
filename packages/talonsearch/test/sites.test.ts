// What a page of another site cannot do to a server that this machine reaches.
import { afterAll, beforeAll, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { addressOf } from "./address.ts";
import { exe } from "./cli.ts";

const bin = path.resolve(import.meta.dir, `../../../target/release/talonsearchd${exe}`);
const isUnix = process.platform !== "win32";
const servers: ChildProcess[] = [];
let dir = "";
let plain: number;
let socket = "";

async function serve(name: string, args: string[], env: Record<string, string> = {}) {
  const at = ["--data-dir", path.join(dir, name), "--http", "127.0.0.1:0"];
  const server = spawn(bin, [...at, ...args], {
    stdio: ["ignore", "ignore", "pipe"],
    env: { ...process.env, ...env },
  });
  servers.push(server);
  return Number((await addressOf(server)).split(":")[1]);
}

/** Sends the bytes as they are, and returns all that comes back until the server closes. */
function send(to: number | string, text: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const conn = typeof to === "string" ? net.connect(to) : net.connect(to, "127.0.0.1");
    let got = "";
    conn.on("data", (chunk) => (got += String(chunk)));
    conn.on("close", () => resolve(got));
    conn.on("error", reject);
    conn.write(text);
  });
}

function request(route: string, headers: string[], body = "", close = true): string {
  const all = [
    ...headers,
    `Content-Length: ${body.length}`,
    ...(close ? ["Connection: close"] : []),
  ];
  return `${route} HTTP/1.1\r\n${all.join("\r\n")}\r\n\r\n${body}`;
}

const status = (answer: string) => Number(answer.split(" ")[1]);
const statuses = (answers: string) =>
  [...answers.matchAll(/HTTP\/1\.1 (\d+)/g)].map((m) => Number(m[1]));
const codes = (answer: string) => [...answer.matchAll(/"code":"(\w+)"/g)].map((m) => m[1]);

beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_sites_"));
  socket = path.join(dir, "s.sock");
  plain = await serve("plain", isUnix ? ["--http-unix", socket] : []);
  await fetch(`http://127.0.0.1:${plain}/indexes/a`, { method: "POST" });
  await fetch(`http://127.0.0.1:${plain}/indexes/a/documents`, {
    method: "POST",
    body: '[{"id":1,"title":"mug"}]',
  });
});

afterAll(() => {
  for (const server of servers) {
    server.kill();
  }
  fs.rmSync(dir, { recursive: true, force: true });
});

const doc = '[{"id":2,"title":"cup"}]';
const routes: [string, string?][] = [
  ["GET /"],
  ["GET /health"],
  ["GET /metrics"],
  ["GET /slow"],
  ["GET /indexes"],
  ["GET /nothing"],
  ["POST /search", '{"q":"mug","indexes":["a"]}'],
  ["POST /complete", '{"q":"mu","indexes":["a"]}'],
  ["POST /indexes/b", "{}"],
  ["DELETE /indexes/a"],
  ["GET /aliases"],
  ["PUT /aliases/live", '{"index":"a"}'],
  ["DELETE /aliases/live"],
  ["GET /indexes/a/stats"],
  ["GET /indexes/a/search?q=mug"],
  ["POST /indexes/a/search", '{"q":"mug"}'],
  ["POST /indexes/a/msearch", '[{"q":"mug"}]'],
  ["GET /indexes/a/complete?q=mu"],
  ["POST /indexes/a/complete", '{"q":"mu"}'],
  ["GET /indexes/a/ids?q=mug"],
  ["POST /indexes/a/ids", '{"q":"mug"}'],
  ["POST /indexes/a/documents", doc],
  ["PUT /indexes/a/documents", doc],
  ["PATCH /indexes/a/documents", doc],
  ["DELETE /indexes/a/documents", '{"ids":[1]}'],
  ["POST /indexes/a/documents/get", '{"ids":[1]}'],
  ["GET /indexes/a/documents/1"],
  ["PATCH /indexes/a/documents/1", '{"title":"cup"}'],
  ["DELETE /indexes/a/documents/1"],
  ["POST /indexes/a/sync", "{}"],
  ["POST /indexes/a/sync/x", doc],
  ["POST /indexes/a/sync/x/commit"],
  ["DELETE /indexes/a/sync/x"],
  ["POST /indexes/a/persist"],
  ["POST /indexes/a/flush"],
  ["POST /indexes/a/compact"],
  ["OPTIONS /indexes/a/documents"],
  ["HEAD /health"],
];

test("no route answers a page of another site, or by a name that is not the server's", async () => {
  const host = `Host: localhost:${plain}`;
  for (const [route, body] of routes) {
    const other = ["Content-Type: text/plain", "Origin: https://other.example"];
    const byOrigin = await send(plain, request(route, [host, ...other], body));
    expect([route, status(byOrigin), codes(byOrigin)]).toEqual([
      route,
      403,
      ["origin_not_allowed"],
    ]);
    // The page has the name of the server then, so its origin is right.
    const name = `other.example:${plain}`;
    const byHost = await send(
      plain,
      request(route, [`Host: ${name}`, `Origin: http://${name}`], body),
    );
    expect([route, status(byHost), codes(byHost)]).toEqual([route, 403, ["host_not_allowed"]]);
  }
  const docs = await fetch(`http://127.0.0.1:${plain}/indexes/a/search?q=mug%20OR%20cup`);
  expect(await docs.json()).toMatchObject({ total_hits: 1, hits: [{ id: 1 }] });
  const indexes = await fetch(`http://127.0.0.1:${plain}/indexes`);
  expect(await indexes.text()).not.toContain('"b"');
});

test("a request is refused before its body is there", async () => {
  const head = `POST /indexes/a/documents HTTP/1.1\r\nHost: localhost\r\nOrigin: null\r\n`;
  const expects = `${head}Content-Length: 24\r\nExpect: 100-continue\r\n\r\n`;
  const answer = await send(plain, expects);
  expect(answer).toStartWith("HTTP/1.1 403 ");
  expect(codes(answer)).toEqual(["origin_not_allowed"]);
  expect(status(await send(plain, `${head}Transfer-Encoding: chunked\r\n\r\n`))).toBe(403);
  // One that sends everything first gets its answer, too.
  const large = await send(
    plain,
    request("POST /indexes/a/documents", ["Origin: null"], " ".repeat(9 << 20)),
  );
  expect(status(large)).toBe(403);
});

test("a good request before a bad one on the same connection is answered alone", async () => {
  const good = request("GET /health", [`Host: 127.0.0.1:${plain}`], "", false);
  const bad = request("POST /indexes/a/flush", ["Host: localhost.other.example"], "", false);
  const answers = await send(plain, good + good + bad + good);
  expect(statuses(answers)).toEqual([200, 200, 403]);
  // What one request says does not count for the next.
  const last = request("GET /health", [`Host: 127.0.0.1:${plain}`]);
  const without = request("GET /health", [], "", false);
  const own = request("GET /health", ["Host: [::1]:7700", "Origin: http://[::1]:7700"], "", false);
  expect(statuses(await send(plain, own + without + last))).toEqual([200, 200, 200]);
});

test("programs that send neither header are answered", async () => {
  expect(status(await send(plain, "GET /health HTTP/1.0\r\n\r\n"))).toBe(200);
  const two = await send(plain, request("GET /health", ["Host: localhost", "Host: 127.0.0.1"]));
  expect([status(two), codes(two)]).toEqual([400, ["invalid_host"]]);
});

test.if(isUnix)("a Unix socket is not checked, as no browser reaches it", async () => {
  const headers = ["Host: other.example", "Origin: https://other.example"];
  expect(status(await send(socket, request("GET /health", headers)))).toBe(200);
});

test("the errors name the setting, and the setting helps", async () => {
  const refused = await send(plain, request("GET /health", ["Host: search.example.com"]));
  expect(refused).toContain("the name search.example.com.");
  expect(refused).toContain("--allowed-hosts");
  const site = "https://app.example.com";
  const page = await send(plain, request("GET /health", ["Host: localhost", `Origin: ${site}`]));
  expect(page).toContain(`TALONSEARCH_CORS_ORIGIN to ${site}.`);

  const set = await serve("set", ["--cors-origin", site], {
    TALONSEARCH_ALLOWED_HOSTS: "a.example, search.example.com",
  });
  const answer = await send(
    set,
    request("OPTIONS /indexes/a/documents", ["Host: search.example.com", `Origin: ${site}`]),
  );
  expect(answer).toStartWith("HTTP/1.1 204 ");
  expect(answer).toContain(`Access-Control-Allow-Origin: ${site}\r\n`);
  // Of a proxy that sends its own name.
  expect(status(await send(set, request("GET /health", ["Host: app.example.com"])))).toBe(200);
  expect(status(await send(set, request("GET /health", ["Host: b.example"])))).toBe(403);
  const other = ["Host: localhost", "Origin: https://other.example"];
  expect(status(await send(set, request("GET /health", other)))).toBe(403);

  const wrong = spawn(bin, ["--allowed-hosts", "https://a.example"], {
    stdio: ["ignore", "ignore", "pipe"],
  });
  await expect(addressOf(wrong)).rejects.toThrow("without https://");
});

test("a server that other machines reach answers to every name, unless it has a list", async () => {
  const reachable = async (...args: string[]) => {
    const server = spawn(
      bin,
      ["--data-dir", path.join(dir, `open${args.length}`), "--http", "0.0.0.0:0", ...args],
      {
        stdio: ["ignore", "ignore", "pipe"],
      },
    );
    servers.push(server);
    return Number(/:(\d+)$/.exec(await addressOf(server))?.[1]);
  };
  const open = await reachable();
  const ask = async (port: number, ...headers: string[]) =>
    status(await send(port, request("GET /health", headers)));
  expect(await ask(open, "Host: search:7700")).toBe(200);
  expect(await ask(open, "Host: search:7700", "Origin: http://search:7700")).toBe(200);
  expect(await ask(open, "Host: search:7700", "Origin: https://other.example")).toBe(403);
  const listed = await reachable("--allowed-hosts=search");
  expect(await ask(listed, "Host: search:7700")).toBe(200);
  expect(await ask(listed, "Host: other.example")).toBe(403);
});

test("cross-site Sec-Fetch-Site requests without Origin or across schemes are refused", async () => {
  const host = `Host: 127.0.0.1:${plain}`;
  for (const site of ["cross-site", "same-site"]) {
    const res = await send(
      plain,
      request("GET /indexes/a/search?q=mug", [host, `Sec-Fetch-Site: ${site}`]),
    );
    expect([site, status(res), codes(res)]).toEqual([site, 403, ["origin_not_allowed"]]);
  }
  for (const site of ["same-origin", "none"]) {
    const res = await send(
      plain,
      request("GET /indexes/a/search?q=mug", [host, `Sec-Fetch-Site: ${site}`]),
    );
    expect([site, status(res)]).toEqual([site, 200]);
  }
  // Behind a proxy without port, http Origin + Sec-Fetch-Site: cross-site is refused without cors_origin.
  const open = spawn(bin, ["--data-dir", path.join(dir, "open-sfs"), "--http", "0.0.0.0:0"], {
    stdio: ["ignore", "ignore", "pipe"],
  });
  servers.push(open);
  const openPort = Number(/:(\d+)$/.exec(await addressOf(open))?.[1]);
  const schemeMismatch = await send(
    openPort,
    request(
      "POST /indexes/a/search",
      [
        "Host: search.example.com",
        "Origin: http://search.example.com",
        "Sec-Fetch-Site: cross-site",
      ],
      '{"q":"mug"}',
    ),
  );
  expect([status(schemeMismatch), codes(schemeMismatch)]).toEqual([403, ["origin_not_allowed"]]);

  const star = await serve("star", ["--cors-origin", "*"]);
  const starOk = await send(
    star,
    request("GET /health", [`Host: 127.0.0.1:${star}`, "Sec-Fetch-Site: cross-site"]),
  );
  expect(status(starOk)).toBe(200);

  const cors = await serve("cors-sfs", ["--cors-origin", "https://app.example.com"]);
  const corsNoOrigin = await send(
    cors,
    request("GET /health", [`Host: 127.0.0.1:${cors}`, "Sec-Fetch-Site: cross-site"]),
  );
  expect([status(corsNoOrigin), codes(corsNoOrigin)]).toEqual([403, ["origin_not_allowed"]]);
  const corsOk = await send(
    cors,
    request("GET /health", [
      `Host: 127.0.0.1:${cors}`,
      "Origin: https://app.example.com",
      "Sec-Fetch-Site: cross-site",
    ]),
  );
  expect(status(corsOk)).toBe(200);
});
