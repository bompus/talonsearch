import { expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const SCRIPT = path.resolve(import.meta.dir, "../../../scripts/own-temp.ts");
/** Starts one program in the temporary folder and one elsewhere, takes the rights to a folder away, says so and waits. */
const WAITS = `
  const { spawn } = await import("node:child_process");
  const fs = await import("node:fs");
  const dir = (await import("node:os")).tmpdir();
  fs.mkdirSync(dir + "/db/files", { recursive: true });
  fs.writeFileSync(dir + "/db/files/one", "");
  fs.chmodSync(dir + "/db/files", 0o500);
  fs.mkdirSync(dir + "/none", { mode: 0 });
  const pids = [dir + "/db", "/"].map((cwd) => {
    // One without the variable, one outside of the folder.
    const env = cwd === "/" ? process.env : {};
    return spawn("/bin/sleep", ["60"], { cwd, env, stdio: "ignore", detached: true }).pid;
  });
  console.log(JSON.stringify({ dir, pids }));
  setTimeout(() => {}, 60_000);
`;
const RUNS = {
  "a command": [SCRIPT, process.execPath, "-e", WAITS],
  "bun test": [
    "-e",
    `(await import(${JSON.stringify(SCRIPT)})).useOwnTemp(); await (async () => {${WAITS}})();`,
  ],
};

/** Whether a program runs. Nobody may have waited for one that has ended, so it can still have its number. */
const runs = (pid: number): boolean =>
  !/^(Z.*)?$/.test(
    spawnSync("ps", ["-o", "stat=", "-p", `${pid}`], { encoding: "utf8" }).stdout.trim(),
  );

for (const [name, args] of Object.entries(RUNS)) {
  test.skipIf(process.platform === "win32")(
    `${name} that is stopped leaves no folder and no program, and one that is killed only until the next`,
    async () => {
      const parent = fs.mkdtempSync(path.join(os.tmpdir(), "parent_"));
      const env = { ...process.env, TMPDIR: parent };
      const next = (script = "exit 3") =>
        spawnSync(process.execPath, [SCRIPT, "sh", "-c", script], { env, encoding: "utf8" });
      for (const [signal, code] of [
        ["SIGTERM", 143],
        ["SIGINT", 130],
        ["SIGHUP", 129],
        ["SIGKILL", null],
      ] as const) {
        const child = spawn(process.execPath, args, { env, stdio: ["ignore", "pipe", "inherit"] });
        const said = await new Promise<string>((resolve, reject) => {
          child.stdout.once("data", (chunk: Buffer) => resolve(String(chunk)));
          child.once("exit", (exit) => reject(new Error(`ended with ${exit}`)));
        });
        const { dir, pids } = JSON.parse(said) as { dir: string; pids: number[] };
        expect(path.dirname(dir)).toBe(parent);
        const ended = new Promise((resolve) => child.once("exit", resolve));
        expect(next().status).toBe(3);
        expect(fs.readdirSync(parent), "beside another run").toEqual([path.basename(dir)]);
        child.kill(signal);
        expect(await ended, signal).toBe(code);
        expect(fs.existsSync(dir), signal).toBe(signal === "SIGKILL");
        next();
        expect(fs.readdirSync(parent), signal).toEqual([]);
        if (process.platform === "linux") {
          // On a busy machine it takes a moment until a killed program is gone.
          const until = Date.now() + 5_000;
          while (pids.some(runs) && Date.now() < until) {
            await Bun.sleep(20);
          }
          expect(pids.filter(runs), signal).toEqual([]);
        } else {
          pids.forEach((pid) => process.kill(pid));
        }
      }
    },
    20_000,
  );
}
