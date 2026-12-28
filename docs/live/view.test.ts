import { expect, test } from "bun:test";
import type { Engine } from "./engine.ts";
import { ask, hits, type Schema } from "./view.ts";

/** An engine that has only the word `mugs`, in the documents given. */
function engine(...docs: Record<string, unknown>[]): Engine {
  const search = ({ q }: { q: string }) => {
    const found = q === "" || /\bmugs\b/.test(q) ? docs : [];
    return { hits: found.map((doc, id) => ({ id, score: 1, doc })), total_hits: found.length };
  };
  return { search } as unknown as Engine;
}

test.each([
  ["mugs cofee", ["cofee"]],
  ["@(title,text) mugs", []],
  ['mugs NOT "camping"', []],
  ['NOT "camping" mugs blankte', ["blankte"]],
  ["mugs -(blankte stove)", []],
  ["mugs NOT (blankte stove) cofee", ["cofee"]],
  ["mugs -blankte -@title:stove", []],
  ["(cofee|-blankte) mugs", ["cofee"]],
  ["mugs well-blankte NOT", []],
])("names the words of %p that no document has", (q, missing) => {
  const { note } = ask(engine({}), { q, filter: {}, sort: "", allow_typos: true }, {}, 1);
  expect([...note.matchAll(/“(.*?)”/g)].map(([, word]) => word!)).toEqual(missing);
});

test("says what a filter does to the words like one that no document has", () => {
  const search = { q: "mugs blankte", filter: { kind: "tent" }, sort: "", allow_typos: true };
  const { note } = ask(engine({}), search, {}, 1);
  expect(note).toEndWith("No similar word is in a document that the filters allow either.");
});

test.each<[Schema["fields"], Record<string, unknown>, string]>([
  [undefined, { title: "Enamel mug" }, "Enamel mug"],
  [{ name: "title" }, { name: "Enamel mug" }, "Enamel mug"],
  [
    { name: "title", kind: { is: "filter title" } },
    { name: "Enamel mug", kind: ["kitchen", "camping"] },
    "Enamel mug kitchen camping",
  ],
  [{ name: "title" }, {}, "Document 0"],
])("shows the title that %j names", (fields, doc, title) => {
  const search = { q: "", filter: {}, sort: "", allow_typos: false };
  expect(JSON.stringify(hits(ask(engine(doc), search, { fields }, 1)))).toContain(
    JSON.stringify(["strong", {}, title]),
  );
});
