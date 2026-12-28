import { body, languages, type Search } from "./code.ts";
import type { Engine, Found, Hit } from "./engine.ts";
import type { Tree } from "./tree.ts";

/** What an example starts with. The documents and the settings are JSON, as an author wrote them. */
export interface Example {
  schema: string;
  docs: string;
  search: Search;
  /** A misspelled word of six letters or more that `correct_typos` finds a document for. */
  typo: string;
}

export interface Schema {
  fields?: Record<string, string | { is: string }>;
}

/** The fields that have one of these words. */
function named({ fields }: Schema, ...words: string[]): string[] {
  const listed = Object.entries(fields ?? { title: "title", body: "text" });
  return listed.filter(([, is]) => wordOf(is, words)).map(([name]) => name);
}

function wordOf(is: string | { is: string }, words: string[]): string | undefined {
  return (typeof is === "string" ? is : is.is).split(/\s+/).find((word) => words.includes(word));
}

const COMPARED = ["filter", "number", "date"];

/** What a search found, and what is needed to show it. */
export interface Answer {
  found: Found;
  schema: Schema;
  documents: number;
  /** Why the results are as they are, where a reader may wonder. */
  note: string;
  /** Nothing was found, and correcting typing mistakes may help. */
  offer: boolean;
}

// Characters that no text has: the engine puts them around each match, and `marked` makes elements of them.
const MARK = "\uE000";
const MARK_END = "\uE001";

/** Asks for what the page shows in code, with marks that are safe to find again. */
export function ask(engine: Engine, search: Search, schema: Schema, documents: number): Answer {
  const found = engine.search({ ...body(search), highlight_pre: MARK, highlight_post: MARK_END });
  const finds = (q: string) =>
    engine.search({ q, limit: 1, correct_typos: search.correct_typos }).total_hits > 0;
  const nothing = found.total_hits === 0;
  const filtered = Object.keys(search.filter).length > 0;
  const answer = { found, schema, documents, note: "", offer: false };
  if (nothing && filtered && finds(search.q)) {
    answer.note = "The filters leave out everything that this search finds.";
  } else if (search.correct_typos) {
    answer.note = uncorrected(engine, search, found, filtered);
  } else if (nothing) {
    answer.note = "Is there a typing mistake in the search?";
    answer.offer = true;
  }
  return answer;
}

/** Why `correct_typos` left words as they are. Its rules are in docs/searching.md. */
function uncorrected(engine: Engine, { q }: Search, found: Found, filtered: boolean): string {
  const corrected = new Set(found.corrected?.map(({ word }) => word));
  const words = plainWords(q);
  const missing = words.filter(
    (word) => !corrected.has(word) && engine.search({ q: word, limit: 1 }).total_hits === 0,
  );
  const listed = (words: string[]) => words.map((word) => `“${word}”`).join(", ");
  const short = missing.filter((word) => word.length < 6);
  const long = missing.filter((word) => word.length >= 6);
  const notes = [];
  if (short.length > 0) {
    notes.push(
      `Not in any document: ${listed(short)}. Only words of six letters or more are corrected.`,
    );
  }
  if (long.length > 0) {
    const allowed = filtered ? " that the filters allow" : "";
    const together = words.length > 1 ? " together with the other words" : "";
    notes.push(
      `Not in any document: ${listed(long)}. A word is only corrected to a similar one in a document${allowed}${together}.`,
    );
  }
  if (notes.length === 0 && corrected.size === 0) {
    notes.push(
      found.total_hits > 0
        ? "There was nothing to correct."
        : "Nothing was corrected. Words in quotes or with a sign, such as camp*, stay as typed.",
    );
  }
  return notes.join(" ");
}

/** What `plainWords` leaves out: phrases, lists of fields such as `@(title,text)`, and what `-` or `NOT` excludes. */
const NOT_PLAIN =
  /"[^"]*"?|@\([^)]*\)?|(?<![^\s(|])(?:-|NOT\s+)(?:"[^"]*"?|(?:@\([^)]*\)?:?)?\([^)]*\)?|\S+)/g;

/** The words that stand for themselves: not in quotes, excluded, or part of a sign such as `camp*` or `@title`. */
function plainWords(q: string): string[] {
  const words = q
    .replace(NOT_PLAIN, " ")
    .split(/[\s()|,.!?]+/)
    .filter((word) => /^\p{L}+$/u.test(word) && !["AND", "OR", "NOT"].includes(word));
  return [...new Set(words.map((word) => word.toLowerCase()))];
}

/** The whole example without a script: its documents, its settings, a search and what that finds. */
export function still({ schema, docs, search }: Example, answer: Answer): Tree[] {
  return [
    [
      "div",
      { class: "search" },
      ["p", { class: "name" }, "Search"],
      ["pre", {}, ["code", {}, search.q]],
      ["div", { class: "demo-says", role: "status" }, ...says(answer)],
      hits(answer),
      ["p", { class: "demo-note" }, "The engine runs in this page. Nothing you type is sent."],
    ],
    [
      "div",
      {},
      ["p", { class: "name" }, "The same search in your code"],
      [
        "pre",
        { class: "code", tabindex: "0", role: "region", "aria-label": "Code" },
        codeOf("TypeScript", search),
      ],
      ["p", { class: "name" }, "Documents"],
      ["pre", { class: "docs", tabindex: "0", role: "region", "aria-label": "Documents" }, docs],
      ["p", { class: "name" }, "Settings"],
      ["pre", { class: "schema", tabindex: "0", role: "region", "aria-label": "Settings" }, schema],
    ],
  ];
}

export function codeOf(language: string, search: Search): string {
  return languages[language]!(search);
}

function countOf({ found, documents }: Answer): string {
  return `${found.total_hits} of ${documents} ${documents === 1 ? "document" : "documents"} found`;
}

/** What an answer says beside its hits. A screen reader reads it with each answer. */
export function says(answer: Answer): Tree[] {
  const trees: Tree[] = [["p", {}, ["strong", {}, countOf(answer)]]];
  for (const { word, taken_for } of answer.found.corrected ?? []) {
    trees.push([
      "p",
      { class: "corrected" },
      "Showing results for ",
      ["strong", {}, taken_for],
      ` instead of “${word}”.`,
    ]);
  }
  if (answer.note) {
    trees.push(["p", {}, answer.note]);
  }
  return trees;
}

export function hits({ found, schema }: Answer): Tree {
  return ["ol", {}, ...found.hits.map((hit) => result(hit, schema))];
}

/** What may help when nothing was found. */
export function offer(): Tree {
  const button: Tree = ["button", { type: "button" }, "Correct typing mistakes"];
  return ["div", { class: "demo-buttons offer" }, button];
}

function result(hit: Hit, schema: Schema): Tree {
  const doc = hit.doc ?? {};
  const title = hit.highlighted_title ?? textOf(doc, named(schema, "title"));
  const snippet = hit.snippet ?? textOf(doc, named(schema, "text", "html"));
  const facts = named(schema, ...COMPARED)
    .filter((name) => doc[name] != null)
    .map((name) => `${name}: ${[doc[name]].flat().join(", ")}`);
  return [
    "li",
    {},
    ["strong", {}, ...marked(title || `Document ${hit.id}`)],
    ["p", {}, ...marked(snippet)],
    ["p", { class: "facts" }, facts.join(" · ")],
  ];
}

function textOf(doc: Record<string, unknown>, names: string[]): string {
  return names
    .flatMap((name) => doc[name] ?? [])
    .join(" ")
    .slice(0, 180);
}

function marked(text: string): Tree[] {
  return text.split(MARK).flatMap((part, i): Tree[] => {
    const end = i === 0 ? -1 : part.indexOf(MARK_END);
    const rest = part.slice(end + 1);
    return end < 0 ? [rest] : [["mark", {}, part.slice(0, end)], rest];
  });
}

/** A control for each of the documents' own fields, set to what `search` has. */
export function controls(schema: Schema, docs: Record<string, unknown>[], search: Search): Tree[] {
  const fields: Tree[] = [];
  const add = (label: string, control: Tree) => fields.push(["label", {}, label, control]);
  const choice = (name: string, chosen: string, options: [string, string][]): Tree => [
    "select",
    { name, autocomplete: "off" },
    ...options.map(([value, text]): Tree => [
      "option",
      { value, selected: value === chosen },
      text,
    ]),
  ];

  const orders: [string, string][] = [["", "Best match first"]];
  for (const name of named(schema, ...COMPARED)) {
    const kind = wordOf(schema.fields![name]!, COMPARED);
    const label = name.charAt(0).toUpperCase() + name.slice(1);
    const wanted = search.filter[name];
    const chosen = typeof wanted === "object" ? String(wanted.max) : String(wanted ?? "");
    if (kind === "filter") {
      const values = [...new Set(docs.flatMap((doc) => doc[name] ?? []).map(String))]
        .filter(Boolean)
        .sort((a, b) => a.localeCompare(b));
      const listed = values.map((value): [string, string] => [value, value]);
      add(label, choice(`text:${name}`, chosen, [["", "Any"], ...listed]));
    } else if (kind === "number") {
      const placeholder = middle(docs.map((doc) => doc[name]));
      const typed = {
        type: "number",
        step: "any",
        inputmode: "decimal",
        placeholder,
        value: chosen,
      };
      add(`${label} at most`, ["input", { name: `number:${name}`, autocomplete: "off", ...typed }]);
      orders.push([name, `${label}, lowest first`], [`-${name}`, `${label}, highest first`]);
    } else {
      orders.push([name, `${label}, oldest first`], [`-${name}`, `${label}, newest first`]);
    }
  }
  if (orders.length > 1) {
    add("Order", choice("sort", search.sort, orders));
  }
  return fields;
}

/** A value that about half of the documents are over, to show what to type. */
function middle(values: unknown[]): string {
  const numbers = values.filter((value) => typeof value === "number").sort((a, b) => a - b);
  return String(numbers[numbers.length >> 1] ?? "");
}

/** The example as a visitor can change it. The answer stays the one that was there. */
export function form(id: string, search: Search, typo: string): Tree {
  return [
    "form",
    { role: "search" },
    [
      "div",
      {},
      [
        "label",
        {},
        "Search",
        [
          "input",
          {
            class: "query",
            type: "search",
            value: search.q,
            autocomplete: "off",
            autocapitalize: "none",
            spellcheck: "false",
            "aria-describedby": `${id}-query-error`,
          },
        ],
      ],
      ["p", { class: "error", id: `${id}-query-error`, role: "status" }],
    ],
    ["div", { class: "controls" }],
    [
      "div",
      { class: "demo-buttons" },
      [
        "label",
        { class: "check" },
        ["input", { type: "checkbox", class: "typos", checked: search.correct_typos }],
        "Correct typing mistakes",
      ],
      ["button", { type: "button", class: "try" }, `Try “${typo}”`],
    ],
  ];
}

export function languageChoice(id: string): Tree {
  return [
    "fieldset",
    { class: "languages" },
    ["legend", {}, "Language"],
    ...Object.keys(languages).map((name, i): Tree => [
      "label",
      {},
      ["input", { type: "radio", name: `${id}-language`, value: name, checked: i === 0 }],
      name,
    ]),
  ];
}

export function editor(id: string, part: "docs" | "schema", json: string): Tree {
  const rows = String(Math.min(json.split("\n").length + 1, 18));
  return [
    "div",
    {},
    ["label", { for: `${id}-${part}` }, part === "docs" ? "Documents" : "Settings"],
    [
      "textarea",
      {
        id: `${id}-${part}`,
        class: part,
        rows,
        spellcheck: "false",
        autocapitalize: "none",
        autocomplete: "off",
        "aria-describedby": `${id}-${part}-error`,
      },
      json,
    ],
    ["p", { class: "error", id: `${id}-${part}-error`, role: "status" }],
  ];
}
