import type { Example } from "./view.ts";

export const products: Example = {
  schema: `{
  "fields": {
    "name": "title",
    "description": "text",
    "kind": "filter",
    "price": "number"
  }
}`,
  docs: `[
  { "id": 1, "name": "Enamel mug",
    "description": "Light and hard to break, for camping",
    "kind": "kitchen", "price": 12.5 },
  { "id": 2, "name": "Camping stove",
    "description": "Boils a mug of water in three minutes",
    "kind": "outdoor", "price": 49 },
  { "id": 3, "name": "Wool blanket",
    "description": "Warm, for cold nights in a tent",
    "kind": "outdoor", "price": 65 },
  { "id": 4, "name": "Steel mug",
    "description": "Two walls keep your coffee hot",
    "kind": "outdoor", "price": 9 },
  { "id": 5, "name": "Coffee grinder",
    "description": "Grinds enough beans for two mugs",
    "kind": "kitchen", "price": 59 }
]`,
  search: { q: "mugs", filter: {}, sort: "", correct_typos: false },
  typo: "blankte",
};
