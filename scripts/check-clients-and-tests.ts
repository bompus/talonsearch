// Builds packages/talonsearch/dist once, then runs scripts/check-clients.sh and the Bun/conformance
// test suites in parallel. Each suite writes to its own log file so output is never interleaved;
// full output is printed as each suite finishes, and the script exits non-zero if either fails.
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const SIGNALS = ["SIGINT", "SIGTERM", "SIGHUP"] as const;
const ROOT = path.resolve(import.meta.dir, "..");
const BUN = process.execPath;

// Build packages/talonsearch/dist once upfront so neither parallel suite mutates dist/ while running.
const buildPkg = spawnSync(BUN, ["run", "build:pkg"], { cwd: ROOT, stdio: "inherit" });
if (buildPkg.error) {
  console.error(`check-clients-and-tests: cannot run build:pkg: ${buildPkg.error.message}`);
  process.exit(127);
}
if (buildPkg.status !== 0) {
  process.exit(
    buildPkg.status ?? (buildPkg.signal ? 128 + os.constants.signals[buildPkg.signal] : 1),
  );
}

interface Suite {
  name: string;
  program: string;
  args: string[];
}

const SUITES: Suite[] = [
  {
    name: "clients",
    program: "bash",
    args: ["scripts/check-clients.sh", "--no-build-pkg"],
  },
  {
    name: "bun-test",
    program: BUN,
    args: [
      "test",
      "--timeout",
      "30000",
      "--parallel",
      "packages/talonsearch/test/",
      "conformance/",
    ],
  },
];

const useProcessGroup = process.platform !== "win32";
const active = new Set<ChildProcess>();
let stoppedSignal: (typeof SIGNALS)[number] | undefined;

function killTree(child: ChildProcess, signal: NodeJS.Signals): void {
  const pid = child.pid;
  if (pid === undefined) {
    return;
  }
  try {
    if (useProcessGroup) {
      process.kill(-pid, signal);
    } else {
      child.kill(signal);
    }
  } catch {
    // Process or process group has already exited.
  }
}

for (const signal of SIGNALS) {
  process.on(signal, () => {
    const nextSignal: NodeJS.Signals = stoppedSignal ? "SIGKILL" : signal;
    stoppedSignal ??= signal;
    for (const child of active) {
      killTree(child, nextSignal);
      setTimeout(() => killTree(child, "SIGKILL"), 10_000).unref();
    }
  });
}

const logDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_parallel_"));

interface Result {
  name: string;
  code: number;
  elapsedMs: number;
}

function runSuite(suite: Suite): Promise<Result> {
  const logPath = path.join(logDir, `${suite.name}.log`);
  const fd = fs.openSync(logPath, "w");
  const startedAt = Date.now();
  let child: ChildProcess;
  try {
    child = spawn(suite.program, suite.args, {
      cwd: ROOT,
      detached: useProcessGroup,
      stdio: ["ignore", fd, fd],
    });
  } finally {
    fs.closeSync(fd);
  }
  active.add(child);

  return new Promise<Result>((resolve) => {
    let settled = false;
    const finish = (code: number): void => {
      if (settled) {
        return;
      }
      settled = true;
      active.delete(child);
      if (useProcessGroup) {
        // Ensure no straggler descendant remains in the suite's process group after exit.
        killTree(child, "SIGKILL");
      }
      const elapsedMs = Date.now() - startedAt;
      const status = code === 0 ? "passed" : `FAILED (exit ${code})`;
      process.stdout.write(
        `\n=== [${suite.name}] ${status} in ${(elapsedMs / 1000).toFixed(2)}s ===\n`,
      );
      if (fs.existsSync(logPath)) {
        const output = fs.readFileSync(logPath);
        if (output.length > 0) {
          process.stdout.write(output);
          if (output.at(-1) !== 0x0a) {
            process.stdout.write("\n");
          }
        }
      }
      resolve({ name: suite.name, code, elapsedMs });
    };

    child.once("error", (err) => {
      process.stderr.write(
        `check-clients-and-tests: cannot run ${suite.name} (${suite.program}): ${err.message}\n`,
      );
      finish(127);
    });
    child.once("exit", (exitCode, signal) => {
      const code = exitCode ?? (signal ? 128 + os.constants.signals[signal] : 1);
      finish(code);
    });
  });
}

try {
  const results = await Promise.all(SUITES.map((suite) => runSuite(suite)));
  if (stoppedSignal !== undefined) {
    process.exitCode = 128 + os.constants.signals[stoppedSignal];
  } else {
    const failed = results.find((r) => r.code !== 0);
    if (failed !== undefined) {
      process.exitCode = failed.code;
    }
  }
} finally {
  for (const child of active) {
    killTree(child, "SIGKILL");
  }
  fs.rmSync(logDir, { recursive: true, force: true });
}
