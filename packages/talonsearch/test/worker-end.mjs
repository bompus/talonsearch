// A worker loads the library first and ends, then the main thread and other workers go on writing and
// searching. An allocator that ties its state to the thread that loaded it crashes here. It has to be
// the whole program, so that nothing loads the library before that worker.
// usage: worker-end.mjs <client module> <library>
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

/** @param {"return" | "exit" | "terminate"} end */
function runWorker(end) {
  return new Promise((resolve, reject) => {
    const [client, libPath] = process.argv.slice(2);
    const worker = new Worker(new URL(import.meta.url), { workerData: { end, client, libPath } });
    let done = false;
    worker.on("error", reject);
    worker.on("message", () => {
      done = true;
      if (end === "terminate") {
        void worker.terminate();
      }
    });
    worker.on("exit", () =>
      done ? resolve(undefined) : reject(new Error(`the worker (${end}) ended before its work`)),
    );
  });
}

if (isMainThread) {
  const [client, libPath] = process.argv.slice(2);
  if (!client || !libPath) {
    throw new Error("usage: worker-end.mjs <client module> <library>");
  }
  for (const end of /** @type {const} */ (["return", "exit", "terminate"])) {
    await runWorker(end);
    await writeAndSearch(client, libPath);
    await Promise.all([runWorker("return"), runWorker("exit"), runWorker("terminate")]);
  }
  await writeAndSearch(client, libPath);
  console.log("every worker ended, and the library still works");
} else {
  const { end, client, libPath } = workerData;
  await writeAndSearch(client, libPath);
  parentPort?.postMessage("done");
  if (end === "exit") {
    // A message may be lost when the worker exits at once.
    setTimeout(() => process.exit(0), 20);
  } else if (end === "terminate") {
    setInterval(() => {}, 1000);
  }
}
