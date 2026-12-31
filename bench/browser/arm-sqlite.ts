import { type Arm, type Found, SEARCHES, type Search } from "./arm.ts";
import { measureIn } from "./measure.ts";

// Only a worker can use the files of a site, where SQLite keeps its database.
const worker = new Worker("./sqlite-worker.js", { type: "module" });
type Answer = { id: number; value?: unknown; error?: string };
const waiting = new Map<number, (answer: Answer) => void>();
worker.onmessage = ({ data }: MessageEvent<Answer>) => waiting.get(data.id)?.(data);
let asked = 0;
function ask<T>(op: string, given?: unknown): Promise<T> {
  const id = asked++;
  return new Promise((resolve, reject) => {
    waiting.set(id, ({ value, error }) => {
      waiting.delete(id);
      if (error === undefined) {
        resolve(value as T);
      } else {
        reject(new Error(error));
      }
    });
    worker.postMessage({ id, op, given });
  });
}

const words = (kind: Search) => SEARCHES[kind].split(" ");
const searches: Partial<Record<Search, string>> = {
  word: SEARCHES.word,
  "both words": SEARCHES["both words"],
  "either word": words("either word").join(" OR "),
  phrase: `"${SEARCHES.phrase}"`,
  filtered: SEARCHES.filtered,
};
const sqlite: Arm = {
  create: () => ask("create"),
  fill: (docs) => ask("fill", docs),
  reopen: () => ask("reopen"),
  search: (kind) =>
    searches[kind] === undefined
      ? undefined
      : ask<Found>("search", [searches[kind], kind === "filtered"]),
  count: (kind) => ask("count", [searches[kind], kind === "filtered"]),
  payload: () => ask<Uint8Array>("payload"),
};
measureIn(sqlite);
