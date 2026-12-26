import { expect, test } from "bun:test";
import { spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";

const BIN =
  process.env["TALONSEARCHD"] ??
  path.resolve(import.meta.dir, "../../../target/release/talonsearchd");

// With few open files, more connections than that make the server say so.
test.skipIf(process.platform === "win32")(
  "a server goes on when nobody reads what it logs",
  async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_log_"));
    const port = 21_700 + (process.pid % 1000);
    const socket = path.join(dir, "s.sock");
    const args = ["--data-dir", dir, "--http", `127.0.0.1:${port}`, "--http-unix", socket];
    const server = spawn("sh", ["-c", 'ulimit -n 64; exec "$0" "$@"', BIN, ...args], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    const open: net.Socket[] = [];
    try {
      await new Promise<void>((resolve, reject) => {
        server.stdout.once("data", () => resolve());
        server.once("exit", (code) => reject(new Error(`talonsearchd exited with ${code}`)));
      });
      server.stderr.destroy();
      for (let i = 0; i < 200; i++) {
        const one = i % 2 ? net.connect(port, "127.0.0.1") : net.connect(socket);
        open.push(one.on("error", () => {}));
      }
      await Bun.sleep(500);
      open.forEach((s) => s.destroy());
      const signal = () => AbortSignal.timeout(5_000);
      const health = `http://127.0.0.1:${port}/health`;
      expect((await fetch(health, { signal: signal() })).status).toBe(200);
      expect((await fetch("http://x/health", { unix: socket, signal: signal() })).status).toBe(200);
    } finally {
      open.forEach((s) => s.destroy());
      server.kill();
      fs.rmSync(dir, { recursive: true, force: true });
    }
  },
  20_000,
);
