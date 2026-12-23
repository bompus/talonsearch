// Build, disk-size and median-latency helpers shared by bench/run.ts and bench/scaling.ts.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { Bench } from "tinybench";

export function ensureReleaseNative(): void {
  const res = spawnSync("bun", ["scripts/ensure-native.mjs", "--release"], {
    cwd: path.resolve(import.meta.dir, ".."),
    stdio: "inherit",
  });
  if (res.status !== 0) {
    throw new Error("failed to ensure release native binaries before benchmarking");
  }
}

export function dirSizeBytes(dir: string): number {
  let total = 0;
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const fp = path.join(dir, e.name);
    total += e.isDirectory() ? dirSizeBytes(fp) : fs.statSync(fp).size;
  }
  return total;
}

/** Exactly `runs` timed calls after `warmups` untimed ones. */
function p50Bench(warmups: number, runs: number): Bench {
  return new Bench({
    time: 0,
    iterations: runs,
    warmup: warmups > 0,
    warmupTime: 0,
    warmupIterations: warmups,
    throws: true,
  });
}

function p50Of(bench: Bench): number {
  const result = bench.tasks[0]?.result;
  if (result?.state !== "completed") {
    throw new Error(`the measurement ended as ${result?.state ?? "missing"}`);
  }
  return result.latency.p50;
}

/** Median milliseconds of `runs` calls after `warmups` untimed ones, unrounded. */
export function measureP50(fn: () => void, warmups: number, runs: number): number {
  const bench = p50Bench(warmups, runs).add("call", fn, { async: false });
  bench.runSync();
  return p50Of(bench);
}

/** `measureP50` for an async call, each awaited before the next. */
export async function measureAsyncP50(
  fn: () => Promise<unknown>,
  warmups: number,
  runs: number,
): Promise<number> {
  const bench = p50Bench(warmups, runs).add("call", fn, { async: true });
  await bench.run();
  return p50Of(bench);
}
