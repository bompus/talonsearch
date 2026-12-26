// A worker loads the library first and ends, then the main thread and other workers go on writing and
// searching. An allocator that ties its state to the thread that loaded it crashes here. It has to be
// the whole program, so that nothing loads the library before that worker.
// usage: worker-end.mjs <client module> <library> <how that worker ends: return, exit or terminate>
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { isMainThread, parentPort, Worker, workerData } from "node:worker_threads";

/** @param {string} client @param {string} libPath */
async function writeAndSearch(client, libPath) {
  const { TalonNativeIndex } = await import(pathToFileURL(client).href);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_worker_end_"));
  try {
    const index = TalonNativeIndex.openOrCreate(dir, { libPath });
    for (let batch = 0; batch < 8; batch++) {
      index.upsert(
        Array.from({ length: 1000 }, (_, i) => ({
          id: batch * 1000 + i + 1,
          title: `title ${i}`,
          body: `common words number${i} and batch${batch} `.repeat(6),
        })),
      );
    }
    index.flush();
    const found = index.search("common", { need_exact_total: true }).total_hits;
    index.close();
    if (found !== 8000) {
      throw new Error(`found ${found} documents instead of 8000`);
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

/** @param {string} client @param {string} libPath @param {string} end */
function runWorker(client, libPath, end) {
  return new Promise((resolve, reject) => {
    const worker = new Worker(new URL(import.meta.url), { workerData: { end, client, libPath } });
    let done = false;
    worker.on("error", reject);
    worker.on("message", () => {
      done = true;
      if (end === "terminate") {
        void worker.terminate();
      } else if (end === "exit") {
        worker.postMessage("exit");
      }
    });
    worker.on("exit", () =>
      done ? resolve(undefined) : reject(new Error(`the worker (${end}) ended before its work`)),
    );
  });
}

if (isMainThread) {
  const [client, libPath, first] = process.argv.slice(2);
  const ends = ["return", "exit", "terminate"];
  if (!client || !libPath || !first || !ends.includes(first)) {
    throw new Error("usage: worker-end.mjs <client module> <library> <return | exit | terminate>");
  }
  await runWorker(client, libPath, first);
  await writeAndSearch(client, libPath);
  await Promise.all(ends.map((end) => runWorker(client, libPath, end)));
  await writeAndSearch(client, libPath);
  console.log("every worker ended, and the library still works");
} else {
  const { end, client, libPath } = workerData;
  await writeAndSearch(client, libPath);
  if (end !== "return") {
    // Keeps the worker until the main thread ends it, or has the message and asks it to exit.
    parentPort?.on("message", () => process.exit(0));
  }
  parentPort?.postMessage("done");
}
