import MiniSearch, { type Options, type SearchOptions } from "minisearch";
import { type Arm, type Doc, FILTER, keep, kept, LIMIT, SEARCHES, type Search } from "./arm.ts";
import { measureIn } from "./measure.ts";

const fields = ["title", "code", "body"];
const options: Options<Doc> = {
  fields,
  storeFields: ["tenant_id", "category", "status", "year", ...fields],
  searchOptions: { combineWith: "AND", boost: { title: 5, code: 2 } },
};
const searches: Partial<Record<Search, SearchOptions>> = {
  word: {},
  "both words": {},
  "either word": { combineWith: "OR" },
  filtered: {
    filter: (hit) =>
      hit["tenant_id"] === FILTER.tenant_id &&
      hit["status"] === FILTER.status &&
      hit["year"] >= FILTER.from,
  },
  typo: { fuzzy: 1 },
};
let index: MiniSearch<Doc>;
const find = (kind: Search) => index.search(SEARCHES[kind], searches[kind]);
const minisearch: Arm = {
  async create() {
    index = new MiniSearch(options);
  },
  async fill(docs) {
    index.addAll(docs);
    await keep(JSON.stringify(index));
  },
  async reopen() {
    index = MiniSearch.loadJSON((await kept()) as string, options);
  },
  search(kind) {
    if (!searches[kind]) {
      return undefined;
    }
    const found = find(kind);
    const ids = found.slice(0, LIMIT).map((hit) => hit.id as number);
    return Promise.resolve({ ids, total: found.length });
  },
  count: (kind) => Promise.resolve(find(kind).length),
  async payload() {
    return new TextEncoder().encode(JSON.stringify(index));
  },
};
measureIn(minisearch);
