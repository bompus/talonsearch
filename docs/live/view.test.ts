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
  ["@(title,body) mugs", []],
  ['mugs NOT "camping"', []],
  ['NOT "camping" mugs blankte', ["blankte"]],
  ["mugs -(blankte stove)", []],
  ["mugs NOT (blankte stove) cofee", ["cofee"]],
  ["mugs -blankte -@title:stove", []],
  ["(cofee|-blankte) mugs", ["cofee"]],
  ["mugs well-blankte NOT", []],
])("names the words of %p that no document has", (q, missing) => {
  const { note } = ask(engine({}), { q, filter: {}, sort: "", correct_typos: true }, {}, 1);
  expect([...note.matchAll(/“(.*?)”/g)].map(([, word]) => word!)).toEqual(missing);
});

test.each([
  ["blankte", "in a document."],
  // `blankte` alone is corrected to `blanket`, which no document has with `mugs`.
  ["mugs blankte", "in a document together with the other words."],
])("says why it leaves the long word in %p", (q, why) => {
  const { note } = ask(engine({}), { q, filter: {}, sort: "", correct_typos: true }, {}, 1);
  expect(note).toEndWith(why);
});

test.each<[Schema["fields"], Record<string, unknown>, string]>([
  [{ title: "name" }, { name: "Enamel mug" }, "Enamel mug"],
  // The engine keeps `kind`, a filter, but not `name`, so it gives the text of both.
  [
    { title: ["name", "kind"] },
    { title: "Enamel mug kitchen", kind: "kitchen" },
    "Enamel mug kitchen",
  ],
  [{ title: ["name", "kind"] }, { name: "Enamel mug", kind: "kitchen" }, "Enamel mug kitchen"],
  [{ title: ["name", "kind"] }, {}, "Document 0"],
])("shows the title that %j names", (fields, doc, title) => {
  const search = { q: "", filter: {}, sort: "", correct_typos: false };
  expect(JSON.stringify(hits(ask(engine(doc), search, { fields }, 1)))).toContain(
    JSON.stringify(["strong", {}, title]),
  );
});
