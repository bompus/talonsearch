// Build, disk-size and median-latency helpers shared by the benchmarks.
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

export function dirSizeBytes(dirPath: string): number {
  let total = 0;
  const walk = (p: string) => {
    let st: fs.Stats;
    try {
      st = fs.lstatSync(p);
    } catch {
      return;
    }
    if (st.isDirectory()) {
      for (const name of fs.readdirSync(p)) {
        walk(path.join(p, name));
      }
    } else if (st.isFile()) {
      total += st.size;
    }
  };
  walk(dirPath);
  return total;
}

/** Takes files out of the system's cache. How much of a cached file counts towards a process depends
 * on how it was written, which made the server's memory at 10 million documents read 205 MB in one
 * run and 357 MB in the next. */
export function dropFromCache(dir: string): void {
  spawnSync("sync", ["-f", dir]);
  for (const e of fs.readdirSync(dir, { withFileTypes: true, recursive: true })) {
    if (e.isFile()) {
      const of = `of=${path.join(e.parentPath, e.name)}`;
      const r = spawnSync("dd", [of, "oflag=nocache", "conv=notrunc,fdatasync", "count=0"]);
      // A file of an engine that still runs may have gone meanwhile.
      if (r.status !== 0 && fs.existsSync(path.join(e.parentPath, e.name))) {
        throw new Error(`cannot drop ${of} from the cache: ${r.stderr}`);
      }
    }
  }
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

/** The mean and the slowest of the medians of several calls. */
export function measureEach(
  calls: (() => void)[],
  warmups: number,
  runs: number,
): { mean: number; slowest: number } {
  const medians = calls.map((call) => measureP50(call, warmups, runs));
  return { mean: medians.reduce((a, b) => a + b) / medians.length, slowest: Math.max(...medians) };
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
