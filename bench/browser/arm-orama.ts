import { create, insertMultiple, load, type RawData, save, search } from "@orama/orama";
import { type Arm, type Doc, FILTER, keep, kept, LIMIT, SEARCHES, type Search } from "./arm.ts";
import { measureIn } from "./measure.ts";

const empty = () =>
  create({
    schema: {
      tenant_id: "number",
      category: "enum",
      status: "enum",
      year: "number",
      code: "string",
      title: "string",
      body: "string",
    } as const,
    components: { tokenizer: { language: "english", stemming: true } },
  });
/** 0 asks for every word, 1 for any. */
const searches: Partial<Record<Search, object>> = {
  word: { threshold: 0 },
  "both words": { threshold: 0 },
  "either word": { threshold: 1 },
  filtered: {
    threshold: 0,
    where: {
      tenant_id: { eq: FILTER.tenant_id },
      status: { eq: FILTER.status },
      year: { gte: FILTER.from },
    },
  },
  typo: { threshold: 0, tolerance: 1 },
};
let index: ReturnType<typeof empty>;
async function find(kind: Search) {
  const boost = { title: 5, code: 2 };
  const found = await search(index, {
    term: SEARCHES[kind],
    limit: LIMIT,
    boost,
    ...searches[kind],
  });
  return { ids: found.hits.map((hit) => Number(hit.id)), total: found.count };
}
const orama: Arm = {
  async create() {
    index = empty();
  },
  async fill(docs: Doc[]) {
    // It takes only text as ID.
    await insertMultiple(
      index,
      docs.map((doc) => ({ ...doc, id: String(doc.id) })),
    );
    await keep(save(index));
  },
  async reopen() {
    index = empty();
    load(index, (await kept()) as RawData);
  },
  search: (kind) => (searches[kind] ? find(kind) : undefined),
  count: async (kind) => (await find(kind)).total,
  async payload() {
    return new TextEncoder().encode(JSON.stringify(save(index)));
  },
};
measureIn(orama);
