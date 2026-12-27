import { expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { removeLeftFolders } from "./folders.ts";

/** A process that makes a folder, starts a program in it, says both and waits. */
const WAITS = `
  const { makeFolder } = await import(${JSON.stringify(path.join(import.meta.dir, "folders.ts"))});
  const { spawn } = await import("node:child_process");
  const fs = await import("node:fs");
  const dir = makeFolder();
  fs.mkdirSync(dir + "/db");
  const program = spawn("sleep", ["60"], { cwd: dir + "/db", stdio: "ignore", detached: true });
  program.once("spawn", () => console.log(JSON.stringify({ dir, pid: program.pid })));
  setTimeout(() => {}, 60_000);
`;

test.skipIf(process.platform === "win32")(
  "a test that is stopped leaves no folder and no database, and one that is killed only until the next",
  async () => {
    const parent = fs.mkdtempSync(path.join(os.tmpdir(), "talon_folders_"));
    try {
      for (const signal of ["SIGTERM", "SIGINT", "SIGKILL"] as const) {
        const env = { ...process.env, TMPDIR: parent };
        const child = spawn(process.execPath, ["-e", WAITS], {
          env,
          stdio: ["ignore", "pipe", "inherit"],
        });
        const said = await new Promise<string>((resolve, reject) => {
          child.stdout.once("data", (chunk: Buffer) => resolve(String(chunk)));
          child.once("exit", (code) => reject(new Error(`ended with ${code}`)));
        });
        const { dir, pid } = JSON.parse(said) as { dir: string; pid: number };
        const ended = new Promise((resolve) => child.once("exit", resolve));
        removeLeftFolders(parent);
        expect(fs.existsSync(dir), "of a process that lives").toBe(true);
        child.kill(signal);
        await ended;
        expect(fs.existsSync(dir), signal).toBe(signal === "SIGKILL");
        removeLeftFolders(parent);
        expect(fs.existsSync(dir), signal).toBe(false);
        if (process.platform === "linux") {
          // Nobody may have waited for it yet, so it can still have its number.
          const state = () =>
            spawnSync("ps", ["-o", "stat=", "-p", `${pid}`], { encoding: "utf8" }).stdout.trim();
          // On a busy machine it takes a moment until a killed program is gone.
          const until = Date.now() + 5_000;
          while (!/^(Z.*)?$/.test(state()) && Date.now() < until) {
            await Bun.sleep(20);
          }
          expect(state(), signal).toMatch(/^(Z.*)?$/);
        } else {
          process.kill(pid);
        }
      }
    } finally {
      fs.rmSync(parent, { recursive: true, force: true });
    }
  },
  20_000,
);
