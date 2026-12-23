import fs from "node:fs";
import { type ArmResult, loadCorpusMeta, localDate } from "./common.ts";
export function save(
  out: string,
  r: Omit<ArmResult, "corpusSha256" | "date" | "docCount" | "notes"> & { notes?: string[] },
) {
  const m = loadCorpusMeta();
  const full: ArmResult = {
    ...r,
    date: localDate(),
    corpusSha256: m.jsonlSha256,
    docCount: m.docCount,
    notes: r.notes ?? [],
  };
  fs.writeFileSync(out, JSON.stringify(full, null, 2) + "\n");
  console.log(
    JSON.stringify({
      arm: r.arm,
      round: r.round,
      build: r.build,
      qSummary: Object.fromEntries(
        Object.entries(r.queries).map(([k, v]) => [
          k,
          { ok: v.supported, hits: v.verifiedHits, total: v.totalHits, p50: v.p50Ms },
        ]),
      ),
    }),
  );
}
/** Sends batches from several clients at once. */
export async function load(
  batches: Generator<string[]>,
  clients: number,
  send: (b: string[], client: number) => Promise<void>,
) {
  await Promise.all(
    Array.from({ length: clients }, async (_, client) => {
      for (let n = batches.next(); !n.done; n = batches.next()) {
        await send(n.value, client);
      }
    }),
  );
}
