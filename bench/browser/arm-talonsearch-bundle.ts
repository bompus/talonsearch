import type { TalonBrowserIndex as Index } from "../../packages/talonsearch/src/browser.ts";
import type { SimpleSearchOptions } from "../../packages/talonsearch/src/types.ts";
import { type Arm, type Doc, FILTER, LIMIT, SEARCHES, type Search } from "./arm.ts";
import { measureIn } from "./measure.ts";

// The package as it is published, which run.ts serves beside this file, plus the .tsb bundle
// that run.ts builds from the same documents with the native library.
const file = "./browser.js";
const { TalonBrowserIndex } = (await import(file)) as { TalonBrowserIndex: typeof Index };
const open = () => TalonBrowserIndex.openBundle<Doc, number>("./search.tsb");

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
const talonsearchBundle: Arm = {
  async create() {
    index = await open();
  },
  async fill() {
    // Nothing to fill: the bundle was built before the page loaded, as at deploy time.
  },
  async reopen() {
    index = await open();
  },
  async payload() {
    return new Uint8Array(await (await fetch("./search.tsb")).arrayBuffer());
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
measureIn(talonsearchBundle);
