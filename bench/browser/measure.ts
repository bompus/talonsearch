/** Runs in the page, and has Tinybench time one engine. */
import { Bench } from "tinybench";
import { type Arm, type Doc, type Search, SEARCHES } from "./arm.ts";

export interface Filled {
  /** Milliseconds until an engine without documents has answered a search. */
  start: number;
  /** Milliseconds until all documents can be found and are kept. */
  fill: number;
  /** The downloadable index payload, base64, where the engine has one. */
  payload?: string;
}

export interface Visit {
  /** Milliseconds until a new page has answered a search in the kept documents. */
  reopen: number;
  searches: Partial<Record<Search, { ms: number; ids: number[]; total: number }>>;
}

export interface Measures {
  fill(): Promise<Filled>;
  visit(withSearches: boolean): Promise<Visit>;
}

async function median(
  options: { time: number; iterations: number; warmup: boolean },
  work: () => Promise<unknown>,
): Promise<number> {
  const bench = new Bench({ ...options, warmupTime: 50, warmupIterations: 5, throws: true });
  bench.add("call", work, { async: true });
  await bench.run();
  const result = bench.tasks[0]?.result;
  if (result?.state !== "completed") {
    throw new Error(`the measurement ended as ${result?.state ?? "missing"}`);
  }
  return result.latency.p50;
}
const once = (work: () => Promise<unknown>) =>
  median({ time: 0, iterations: 1, warmup: false }, work);

/** Playwright returns text faithfully, so bytes travel as base64. */
function base64(bytes: Uint8Array): string {
  let text = "";
  for (let at = 0; at < bytes.length; at += 0x8000) {
    text += String.fromCharCode(...bytes.subarray(at, at + 0x8000));
  }
  return btoa(text);
}

export function measureIn(arm: Arm): void {
  // Payload reporting is never part of the timed fill.
  let filling = false;
  const payload = arm.payload
    ? async () => {
        if (filling) {
          throw new Error("payload() must not run during the timed fill()");
        }
        return base64(await arm.payload!());
      }
    : undefined;
  const measures: Measures = {
    async fill() {
      const docs = (await (await fetch("./docs.json")).json()) as Doc[];
      const start = await once(async () => {
        await arm.create();
        await arm.search("word");
      });
      filling = true;
      let fill: number;
      try {
        fill = await once(() => arm.fill(docs));
      } finally {
        filling = false;
      }
      return { start, fill, payload: payload ? await payload() : undefined };
    },
    async visit(withSearches) {
      const reopen = await once(async () => {
        await arm.reopen();
        await arm.search("word");
      });
      const searches: Visit["searches"] = {};
      for (const kind of withSearches ? (Object.keys(SEARCHES) as Search[]) : []) {
        const found = await arm.search(kind);
        if (found) {
          const total = await arm.count(kind);
          const ms = await median({ time: 200, iterations: 5, warmup: true }, async () =>
            arm.search(kind),
          );
          searches[kind] = { ms, ids: found.ids, total };
        }
      }
      return { reopen, searches };
    },
  };
  Object.assign(window, { measures });
}
