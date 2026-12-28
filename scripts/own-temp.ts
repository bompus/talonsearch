// A temporary folder for one run of the tests, which is removed with all that is in it when they end, fail or are
// stopped. After SIGKILL the next run removes it. Its name has the number of the process that made it, so runs side
// by side leave each other alone. On Linux all programs that a run has started end with it.
//
//   bun scripts/own-temp.ts <command> [args...]
// runs a command with such a folder and exits with its exit code. It lies where TMPDIR says, otherwise in /var/tmp,
// because /tmp can be in memory.
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

// The check scripts look for it too.
const PREFIX = "talon_check_";
const VARIABLES = ["TMPDIR", "TMP", "TEMP"];
const SIGNALS = ["SIGINT", "SIGTERM", "SIGHUP"] as const;
/** Folders of this process that are still there. */
const made = new Set<string>();

/** Ends what still runs in a folder or was started with it as its temporary folder: a database goes on when
 * the test that started it was stopped. Only Linux tells. */
function endAllOf(dir: string): void {
  const starts = VARIABLES.map((name) => `${name}=${dir}`);
  const isOfRun = (pid: string): boolean =>
    `${fs.readlinkSync(`/proc/${pid}/cwd`)}/`.startsWith(`${dir}/`) ||
    fs
      .readFileSync(`/proc/${pid}/environ`, "utf8")
      .split("\0")
      .some((set) => starts.some((start) => set === start || set.startsWith(`${start}/`)));
  for (const pid of process.platform === "linux" ? fs.readdirSync("/proc") : []) {
    try {
      if (/^\d+$/.test(pid) && Number(pid) !== process.pid && isOfRun(pid)) {
        process.kill(Number(pid), "SIGKILL");
      }
    } catch {
      // It has ended, or is someone else's.
    }
  }
}

/** A test that was stopped may have taken the rights to a folder away. */
function giveRightsBack(dir: string): void {
  fs.chmodSync(dir, 0o700);
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      giveRightsBack(path.join(dir, entry.name));
    }
  }
}

function removeFolder(dir: string): void {
  made.delete(dir);
  if (!fs.existsSync(dir)) {
    return;
  }
  endAllOf(dir);
  // Again when a program that has just ended wrote a last file.
  const remove = () =>
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
  try {
    remove();
  } catch {
    giveRightsBack(dir);
    remove();
  }
}

export function removeFolders(): void {
  made.forEach(removeFolder);
}

function isAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (e) {
    return (e as NodeJS.ErrnoException).code === "EPERM";
  }
}

/** Removes the folders of runs that were killed. */
function removeLeftFolders(parent: string): void {
  for (const name of fs.readdirSync(parent)) {
    const pid = new RegExp(`^${PREFIX}(\\d+)_`).exec(name)?.[1];
    if (pid && !isAlive(Number(pid))) {
      try {
        // /var/tmp is everybody's, and a link could lead anywhere.
        const dir = path.join(parent, name);
        const found = fs.lstatSync(dir);
        if (found.isDirectory() && found.uid === (process.getuid?.() ?? found.uid)) {
          removeFolder(dir);
        }
      } catch {
        // Another process is removing it too, or it is someone else's.
      }
    }
  }
}

/** Makes the folder. `removeFolders` removes it. */
function makeFolder(): string {
  const set = VARIABLES.find((name) => process.env[name]);
  // The folder that macOS sets for everybody is so long that no socket would fit under ours.
  const isUsual = !set || process.env[set]!.startsWith("/var/folders/");
  // Without links and `..`, as the system names it for a program that works there.
  const parent = fs.realpathSync(isUsual && fs.existsSync("/var/tmp") ? "/var/tmp" : os.tmpdir());
  removeLeftFolders(parent);
  const dir = fs.mkdtempSync(path.join(parent, `${PREFIX}${process.pid}_`));
  made.add(dir);
  return dir;
}

const withFolder = (dir: string) => Object.fromEntries(VARIABLES.map((name) => [name, dir]));

/** From now on this process and what it starts have a temporary folder of their own. Gives what ends that. */
export function useOwnTemp(): () => void {
  const before = VARIABLES.map((name) => [name, process.env[name]] as const);
  Object.assign(process.env, withFolder(makeFolder()));
  for (const signal of SIGNALS) {
    process.once(signal, () => {
      removeFolders();
      process.exit(128 + os.constants.signals[signal]);
    });
  }
  return () => {
    for (const [name, value] of before) {
      if (value === undefined) {
        delete process.env[name];
      } else {
        process.env[name] = value;
      }
    }
    removeFolders();
  };
}

/** Whether this process runs in `runInOwnTemp`. */
export const hasOwnTemp = (): boolean => path.basename(os.tmpdir()).startsWith(PREFIX);

/** Runs a command with a temporary folder of its own and gives its exit code. When this process is stopped, so is the
 * command, and the folder is removed once it has ended. */
export async function runInOwnTemp(program: string, args: string[]): Promise<number> {
  const env = { ...process.env, ...withFolder(makeFolder()) };
  let stopped: (typeof SIGNALS)[number] | undefined;
  // Before the command starts, or a signal that comes at once ends this process and leaves the command and the folder.
  for (const signal of SIGNALS) {
    process.on(signal, () => {
      // At the second time, or when it takes too long, it has no choice.
      child.kill(stopped ? "SIGKILL" : signal);
      stopped ??= signal;
      setTimeout(() => child.kill("SIGKILL"), 10_000).unref();
    });
  }
  const child = spawn(program, args, { env, stdio: "inherit" });
  const code = await new Promise<number>((resolve) => {
    child.once("error", (e) => {
      console.error(`own-temp: cannot run ${program}: ${e.message}`);
      resolve(127);
    });
    child.once("exit", (exit, signal) =>
      resolve(exit ?? 128 + (signal ? os.constants.signals[signal] : 0)),
    );
  });
  removeFolders();
  return stopped ? 128 + os.constants.signals[stopped] : code;
}

if (import.meta.main) {
  const [program, ...args] = process.argv.slice(2);
  if (program === undefined) {
    console.error("usage: bun own-temp.ts <command> [args...]");
    process.exit(2);
  }
  process.exit(await runInOwnTemp(program, args));
}
