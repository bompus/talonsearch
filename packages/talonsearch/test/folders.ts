import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const PREFIX = "talon_cli_test_";
/** Folders of this process that are still there. */
const made = new Set<string>();

/** Ends what still runs in a folder: a database goes on when the test that started it was stopped. Each
 * keeps its data directory as its working directory, which only Linux tells. */
function endAllIn(dir: string): void {
  const real = fs.realpathSync(dir);
  for (const pid of process.platform === "linux" ? fs.readdirSync("/proc") : []) {
    try {
      if (/^\d+$/.test(pid) && fs.readlinkSync(`/proc/${pid}/cwd`).startsWith(`${real}/`)) {
        process.kill(Number(pid), "SIGKILL");
      }
    } catch {
      // It has ended, or is someone else's.
    }
  }
}

function removeFolder(dir: string): void {
  made.delete(dir);
  if (!fs.existsSync(dir)) {
    return;
  }
  endAllIn(dir);
  // Again when a program that has just ended wrote a last file.
  fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
}

/** For `cleanup.ts`, once all test files have run. */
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

/** Removes the folders of test processes that were killed. Their names have the number of the process. */
export function removeLeftFolders(parent = os.tmpdir()): void {
  for (const name of fs.readdirSync(parent)) {
    const pid = new RegExp(`^${PREFIX}(\\d+)_`).exec(name)?.[1];
    if (pid && !isAlive(Number(pid))) {
      try {
        removeFolder(path.join(parent, name));
      } catch {
        // Another process is removing it too, or it is someone else's.
      }
    }
  }
}

let isReady = false;

/** Makes a folder that is removed when all tests have ended, also when they are stopped. After Ctrl+C, which
 * `bun test` keeps for itself, and after SIGKILL the next run removes it. */
export function makeFolder(): string {
  if (!isReady) {
    isReady = true;
    removeLeftFolders();
    for (const [signal, number] of [
      ["SIGINT", 2],
      ["SIGTERM", 15],
      ["SIGHUP", 1],
    ] as const) {
      process.once(signal, () => {
        removeFolders();
        process.exit(128 + number);
      });
    }
  }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `${PREFIX}${process.pid}_`));
  made.add(dir);
  return dir;
}
