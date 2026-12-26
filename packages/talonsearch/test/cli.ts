// The `talonsearch` command, its folders and ports, for the tests that run it.
import { afterAll, beforeAll } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dir, "../../..");
export const exe = process.platform === "win32" ? ".exe" : "";
export const BIN = path.join(REPO_ROOT, `target/release/talonsearch${exe}`);

export let tmpDir = "";

beforeAll(() => {
  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_cli_test_"));
});
afterAll(() => {
  fs.rmSync(tmpDir, { recursive: true, force: true });
});

export function project(name: string, config?: unknown): string {
  const dir = path.join(tmpDir, name);
  fs.mkdirSync(dir, { recursive: true });
  if (config) {
    fs.writeFileSync(path.join(dir, "talonsearch.json"), JSON.stringify(config));
  }
  return dir;
}

export function run(cwd: string, args: string[], env: Record<string, string> = {}, input = "") {
  const r = spawnSync(BIN, args, {
    cwd,
    input,
    encoding: "utf8",
    env: { ...process.env, DATABASE_URL: "", ...env },
  });
  return {
    code: r.status,
    err: r.stderr,
    out: r.stdout,
    json: r.stdout.startsWith("{") ? JSON.parse(r.stdout) : undefined,
  };
}

/** Listens on a port until the process ends or `close` is called, unless something else does. */
function listenOn(port: number): Promise<net.Server | undefined> {
  return new Promise((resolve, reject) => {
    const s = net.createServer().once("error", (e: NodeJS.ErrnoException) => {
      if (e.code === "EADDRINUSE") {
        resolve(undefined);
      } else {
        reject(e);
      }
    });
    s.listen(port, "127.0.0.1", () => resolve(s.unref()));
  });
}

let lastPort = 0;
let claim: Promise<unknown> | undefined;

/** Takes 200 ports for this process alone, by keeping the first one. Below the ports that systems hand
 * out by themselves, so that nothing takes one while its server restarts. */
async function claimPorts(): Promise<void> {
  for (let i = 0; i < 50; i++) {
    const first = 21_000 + ((process.pid + i) % 50) * 200;
    if (await listenOn(first)) {
      lastPort = first;
      return;
    }
  }
  throw new Error("no 200 free ports from 21,000 to 31,000");
}

export async function freePort(): Promise<number> {
  await (claim ??= claimPorts());
  const port = ++lastPort;
  const free = await listenOn(port);
  if (!free) {
    return freePort();
  }
  await new Promise((done) => free.close(done));
  return port;
}

/** Asks `fn` again until it has something. `null` counts as nothing, as it is what the `exitCode` and
 * `signalCode` of a running process are. */
export async function until<T>(
  label: string | (() => string),
  fn: () => Promise<T | undefined | null | false>,
  seconds = 20,
): Promise<T> {
  const deadline = Date.now() + seconds * 1000;
  for (;;) {
    const v = await fn().catch(() => undefined);
    if (v !== undefined && v !== null && v !== false) {
      return v;
    }
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${typeof label === "string" ? label : label()}`);
    }
    await Bun.sleep(25);
  }
}
