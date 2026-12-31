import type { TalonBrowserIndex as Index } from "../../packages/talonsearch/src/browser.ts";
import type { SimpleSearchOptions } from "../../packages/talonsearch/src/types.ts";
import { CORPUS_FIELDS } from "../corpus.ts";
import { type Arm, type Doc, FILTER, LIMIT, SEARCHES, type Search } from "./arm.ts";

// The package as it is published, which run.ts serves beside this file.
const file = "./browser.js";
const { TalonBrowserIndex } = (await import(file)) as { TalonBrowserIndex: typeof Index };
const open = () =>
  TalonBrowserIndex.openOrCreate<Doc>("docs", { schema: { fields: CORPUS_FIELDS } });

const { tenant_id, status, from } = FILTER;
const searches: Record<Search, [string, SimpleSearchOptions]> = {
  word: [SEARCHES.word, {}],
  "both words": [SEARCHES["both words"].replace(" ", " AND "), {}],
  "either word": [SEARCHES["either word"].replace(" ", " | "), {}],
  phrase: [`"${SEARCHES.phrase}"`, {}],
  filtered: [SEARCHES.filtered, { filter: { tenant_id, status, year: { min: from } } }],
  typo: [`${SEARCHES.typo}~1`, {}],
};
let index: Awaited<ReturnType<typeof open>>;
/** The documents as fetched, kept for payload() after the timed fill. */
let documents: Doc[] | undefined;
export const arm: Arm = {
  async create() {
    index = await open();
  },
  async fill(docs) {
    documents = docs;
    await index.upsert(docs);
  },
  async payload() {
    if (!documents) {
      throw new Error("payload() before fill()");
    }
    return new TextEncoder().encode(JSON.stringify(documents));
  },
  async reopen() {
    index = await open();
  },
  async search(kind) {
    const [q, options] = searches[kind];
    const { hits } = await index.search(q, { ...options, limit: LIMIT });
    return { ids: hits.map((hit) => hit.id) };
  },
  async count(kind) {
    const [q, options] = searches[kind];
    return (await index.search(q, { ...options, need_exact_total: true })).total_hits;
  },
};
