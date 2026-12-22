// Build, disk-size and median-latency helpers shared by bench/run.ts and bench/scaling.ts.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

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

function medianMs(times: number[]): number {
  times.sort((a, b) => a - b);
  return times[Math.floor(times.length / 2)] ?? 0;
}

/** Median milliseconds of `runs` calls after `warmups` untimed ones, unrounded. */
export function measureP50(fn: () => void, warmups: number, runs: number): number {
  for (let i = 0; i < warmups; i++) {
    fn();
  }
  const times: number[] = [];
  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    fn();
    times.push(performance.now() - t0);
  }
  return medianMs(times);
}

/** `measureP50` for an async call, each awaited before the next. */
export async function measureAsyncP50(
  fn: () => Promise<unknown>,
  warmups: number,
  runs: number,
): Promise<number> {
  for (let i = 0; i < warmups; i++) {
    await fn();
  }
  const times: number[] = [];
  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    await fn();
    times.push(performance.now() - t0);
  }
  return medianMs(times);
}
