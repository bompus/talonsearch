// Goes through every way to search and every client with accents that are part of a letter, accents
// that are a character of their own, and Hindi and Tamil, whose words need such marks.
import { afterAll, beforeAll, expect, test } from "bun:test";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonHttpClient } from "../packages/talonsearch/src/http.ts";
import { TalonNativeIndex } from "../packages/talonsearch/src/native.ts";
import type {
  IndexSchema,
  SearchResponse,
  SimpleSearchOptions,
} from "../packages/talonsearch/src/types.ts";
import { addressOf } from "../packages/talonsearch/test/address.ts";

const ROOT = path.resolve(import.meta.dir, "..");
const RELEASE = path.join(ROOT, "target/release");
const apart = (s: string): string => s.normalize("NFD");
const plain = (s: string): string => apart(s).replaceAll(/[\u0300-\u036F]/g, "");

const accented = {
  title: "José Muñoz",
  code: "CAFÉ-7",
  body: "crème brûlée with résumé",
  status: "José",
};
const change = (f: (s: string) => string) =>
  Object.fromEntries(Object.entries(accented).map(([k, v]) => [k, f(v)]));
const DOCS = [
  { id: 1, ...accented },
  { id: 2, ...change(plain) },
  { id: 3, ...change(apart) },
  { id: 4, title: "हिन्दी भाषा", body: "கல்லூரி மாணவர்" },
  // Pieces of the words above, which are other words.
  { id: 5, title: "हिन दी", body: "கல லூரி co operate" },
  { id: 6, title: "co\u00ADoperate", body: "" },
  // Signs that mean something in HTML.
  { id: 7, title: "Tea & milk", body: `salt & <b>"pepper"</b>, Ann's` },
];
const SCHEMA: IndexSchema = {
  fields: { title: "title", code: "code", body: "text", status: "filter" },
  synonyms: [["café", "bistró"]],
};

type Search = [q: string, options: SimpleSearchOptions, ids: number[]];
const ACCENTED = [1, 2, 3];
/** Each is asked as it is here, without accents, and with its accents apart. */
const EVERY_SPELLING: Search[] = [
  ["José", {}, ACCENTED],
  ["CRÈME AND résumé", {}, ACCENTED],
  ["@title muñoz", {}, ACCENTED],
  ["@title crème", {}, []],
  ["@code café", {}, ACCENTED],
  ["@(title,code) josé", {}, ACCENTED],
  ["crè*", {}, ACCENTED],
  ["@title muñ*", {}, ACCENTED],
  ["*rûl*", {}, ACCENTED],
  ["*rèm* *rûl*", {}, ACCENTED],
  ["*xyz*|*ésum*", {}, ACCENTED],
  ["josé~1", {}, ACCENTED],
  ["muñxz~1", {}, ACCENTED],
  ["~brûlxe", {}, ACCENTED],
  ['"crème brûlée"', {}, ACCENTED],
  ['"brûlée crème"', {}, []],
  ['"crème résumé"~2', {}, ACCENTED],
  ["bistró", {}, ACCENTED],
  ['"*rème brûl*"', {}, ACCENTED],
  ['"*rûlée crè*"', {}, []],
  ['@title "josé muñ*"', {}, ACCENTED],
  ['"*sé"', {}, ACCENTED],
  ['"crème brûlée" AND (josé OR xyz*)', {}, ACCENTED],
  ['"*rème brûl*" AND NOT résu*', {}, []],
  ["@title muñoz AND @code café AND @body *ésum*", {}, ACCENTED],
  ['crème -"José Muñoz"', {}, []],
  ["crème AND résxmé~1 AND bistró", {}, ACCENTED],
  ["crème -josé", {}, []],
  ["crème NOT café", {}, []],
  ["crème", { exclude_terms: ["Brûlée"] }, []],
  ["crème", { highlight: true }, ACCENTED],
  ["crè*", { highlight: true }, ACCENTED],
  ["*rèm*", { highlight: true }, ACCENTED],
  ["crèxe~1", { highlight: true }, ACCENTED],
  ['"crème brûlée"', { highlight: true }, ACCENTED],
  ["José", { highlight: true }, ACCENTED],
  ["@title jos*", { highlight: true }, ACCENTED],
  ["*osé*", { highlight: true }, ACCENTED],
  ["joxé~1", { highlight: true }, ACCENTED],
  ['"José Muñoz"', { highlight: true }, ACCENTED],
  ['"*rème brûl*"', { highlight: true }, ACCENTED],
  ['"*osé muñ*"', { highlight: true }, ACCENTED],
  ["crème AND (*rèm* | crè*)", { highlight: true }, ACCENTED],
];
const ONE_SPELLING: Search[] = [
  // Filters compare exactly.
  ["crème", { filter: { status: "José" } }, [1]],
  ["crème", { filter: { status: "Jose" } }, [2]],
  ["crème", { filter: { status: apart("José") } }, [3]],
  ["हिन्दी", {}, [4]],
  ["हिन्*", {}, [4]],
  ["*न्द*", {}, [4]],
  ['"हिन्दी भाषा"', {}, [4]],
  ['"*न्दी भा*"', {}, [4]],
  ['"*िन्दी भाषा"', {}, [4]],
  ["हिन्* AND கல்லூரி", {}, [4]],
  ["हिन", {}, [5]],
  ["கல்லூரி", {}, [4]],
  ["கல்*", {}, [4]],
  ["*ல்லூ*", {}, [4]],
  ['"கல்லூரி மாணவர்"', {}, [4]],
  ["லூரி", {}, [5]],
  ["cooperate", {}, [6]],
  ["salt", { highlight: true }, [7]],
  ["salt", { highlight: true, highlight_escape_html: false }, [7]],
  ["résumme crème", { allow_typos: true }, ACCENTED],
  ["résumme crème", { suggest_spelling: true }, ACCENTED],
  ['"crème brûlée" résumme', { allow_typos: true }, ACCENTED],
];
const SEARCHES: Search[] = [
  ...[(s: string) => s, plain, apart].flatMap((f) =>
    EVERY_SPELLING.map(([q, options, ids]): Search => [
      f(q),
      options.exclude_terms ? { exclude_terms: options.exclude_terms.map(f) } : options,
      ids,
    ]),
  ),
  ...ONE_SPELLING,
];
const STRUCTURED = [(s: string) => s, plain, apart].flatMap((f) => [
  { query: { kind: "terms" as const, terms: [f("Crème"), f("Brûlée")], require_all: true } },
  { query: { kind: "phrase" as const, terms: [f("Crème"), f("Brûlée")] } },
  { query: { kind: "prefix" as const, prefix: f("Crè") } },
  {
    query: {
      kind: "phrase" as const,
      terms: [f("RÈME"), f("Brûl")],
      open_start: true,
      open_end: true,
    },
  },
  {
    query: {
      kind: "combined" as const,
      all: [
        { kind: "phrase" as const, terms: [f("Crème"), f("Brûlée")] },
        { kind: "terms" as const, terms: [f("José")], field_mask: "title" as const },
      ],
      none: [{ kind: "prefix" as const, prefix: f("Éxy") }],
      prefer: [{ kind: "infix" as const, needle: f("Ésum") }],
    },
  },
  { query: { kind: "infix" as const, needle: f("Rûl") } },
  {
    query: { kind: "infix_terms" as const, needles: [f("Rûl"), f("Rèm")], require_all: true },
  },
  { query: { kind: "fuzzy" as const, term: f("Crèxe"), max_dist: 1 } },
]);
const COMPLETIONS = ["cr", "crè", apart("crè"), "jose muñ", "हि", "கல்"];

interface Answers {
  searches: (Pick<SearchResponse, "hits" | "similar_words" | "did_you_mean"> | null)[];
  structured: Pick<SearchResponse, "hits">[];
  completions: string[][];
}

function check(who: string, answers: Partial<Answers>): void {
  const ids = (r: Pick<SearchResponse, "hits">) => r.hits.map((h) => Number(h.id)).toSorted();
  answers.searches?.forEach((found, i) => {
    const [q, options, want] = SEARCHES[i] ?? ["", {}, []];
    if (found === null) {
      return;
    }
    const what = `${who}: ${q} ${JSON.stringify(options)}`;
    expect([what, ids(found)]).toEqual([what, want]);
    if (options.highlight) {
      for (const hit of found.hits) {
        // The texts as they were written, with every whole word marked that was searched for.
        const { title = "", body = "" } = DOCS[Number(hit.id) - 1] ?? {};
        const marked = (text: string, isIn: boolean) => {
          const first = text.split(" ").slice(0, words).join(" ");
          const shown =
            options.highlight_escape_html === false
              ? text
              : Bun.escapeHTML(text).replaceAll("&#x27;", "&#39;");
          return isIn ? shown.replace(first, `<mark>${first}</mark>`) : shown;
        };
        const words = q.startsWith('"') ? 2 : 1;
        const inTitle = plain(q).toLowerCase().includes("o");
        expect([what, hit.highlighted_title, hit.snippet]).toEqual([
          what,
          marked(title, inTitle),
          marked(body, !inTitle),
        ]);
      }
    }
    if (options.allow_typos) {
      expect(found.similar_words?.map((s) => [s.word, ...s.similar.map(plain)])).toEqual([
        ["résumme", "resume"],
      ]);
    }
    if (options.suggest_spelling) {
      expect(plain(found.did_you_mean ?? "")).toBe("resume creme");
    }
  });
  for (const [i, found] of (answers.structured ?? []).entries()) {
    const what = `${who}: ${JSON.stringify(STRUCTURED[i])}`;
    expect([what, ids(found)]).toEqual([what, ACCENTED]);
  }
  if (answers.completions) {
    const [any, one, two, last, ...others] = answers.completions;
    expect(any?.map(plain)).toEqual(["creme"]);
    expect([one, two].map((c) => c?.map((s) => s.normalize("NFC")))).toEqual([
      ["crème"],
      ["crème"],
    ]);
    expect(last?.map((s) => s.normalize("NFC"))).toEqual(["jose muñoz"]);
    expect(others).toEqual([["हिन", "हिन्दी"], ["கல்லூரி"]]);
  }
}

function askIndex(index: TalonNativeIndex): Answers {
  return {
    searches: SEARCHES.map(([q, options]) => index.search(q, options)),
    structured: STRUCTURED.map((request) => index.searchStructured(request)),
    completions: COMPLETIONS.map((q) => index.complete(q)),
  };
}

let tmp = "";
let mixed: TalonNativeIndex;
let dir = "";
let asked = "";
beforeAll(() => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "talon_accents_"));
  dir = path.join(tmp, "mixed");
  mixed = TalonNativeIndex.openOrCreate(dir, { schema: SCHEMA });
  mixed.upsert(DOCS.slice(0, 2));
  mixed.flush();
  mixed.upsert(DOCS.slice(2));
  asked = path.join(tmp, "asked.json");
  const searches = SEARCHES.map(([q, options]) => [q, options]);
  fs.writeFileSync(
    asked,
    JSON.stringify({ searches, structured: STRUCTURED, completions: COMPLETIONS }),
  );
});
afterAll(() => {
  mixed.close();
  fs.rmSync(tmp, { recursive: true, force: true });
});

test("in memory, in segments, merged, and for a live reader", () => {
  const index = TalonNativeIndex.openOrCreate(path.join(tmp, "one"), { schema: SCHEMA });
  const reader = TalonNativeIndex.openReadOnlyLive(path.join(tmp, "one"));
  index.upsert(DOCS);
  check("memory", askIndex(index));
  check("reader of memory", askIndex(reader));
  index.flush();
  check("segment", askIndex(index));
  index.upsert(DOCS.slice(1, 3));
  index.flush();
  check("segments", askIndex(index));
  index.compact();
  check("merged", askIndex(index));
  check("reader of a merged segment", askIndex(reader));
  reader.close();
  index.close();
  check("segment and memory", askIndex(mixed));
});

test("over HTTP", async () => {
  const server: ChildProcess = spawn(
    path.join(RELEASE, "talonsearchd"),
    ["--data-dir", path.join(tmp, "server"), "--http", "127.0.0.1:0"],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  try {
    const url = `http://${await addressOf(server)}`;
    const client = new TalonHttpClient({ baseUrl: url });
    await client.createIndex("docs", { schema: SCHEMA });
    await client.upsert("docs", DOCS);
    check("HTTP", {
      searches: await Promise.all(SEARCHES.map(([q, o]) => client.search("docs", q, o))),
      structured: await Promise.all(STRUCTURED.map((r) => client.searchStructured("docs", r))),
      completions: await Promise.all(COMPLETIONS.map((q) => client.complete("docs", q))),
    });
    // Each spelling in an index of its own, searched as one.
    const indexes = ["one", "two", "three"];
    for (const [i, name] of indexes.entries()) {
      await client.createIndex(name, { schema: SCHEMA });
      await client.upsert(
        name,
        DOCS.filter((d) => d.id % 3 === i),
      );
    }
    const ask = async <T>(route: string, request: object): Promise<T> => {
      const body = JSON.stringify({ indexes, ...request });
      const answer = await fetch(`${url}/${route}`, { method: "POST", body });
      return (await answer.json()) as T;
    };
    check("several indexes", {
      searches: await Promise.all(
        SEARCHES.map(([q, options]) => ask<SearchResponse>("search", { q, ...options })),
      ),
      structured: await Promise.all(STRUCTURED.map((r) => ask<SearchResponse>("search", r))),
      completions: await Promise.all(
        COMPLETIONS.map(
          async (q) => (await ask<{ completions: string[] }>("complete", { q })).completions,
        ),
      ),
    });
    for (const q of ["josé", apart("josé"), "jose"]) {
      const answer = await fetch(`${url}/indexes/docs/search?q=${encodeURIComponent(q)}`);
      expect(((await answer.json()) as SearchResponse).hits.length).toBe(3);
    }
  } finally {
    server.kill();
  }
});

const has = (command: string, args: string[]) => spawnSync(command, args).status === 0;
function client(command: string, args: string[], cwd = ROOT): Partial<Answers> {
  const r = spawnSync(command, args, { cwd, encoding: "utf8", timeout: 60_000 });
  if (r.status !== 0) {
    throw new Error(`${command} ${args.join(" ")}: ${r.stderr || r.stdout || r.error}`);
  }
  return JSON.parse(r.stdout) as Partial<Answers>;
}
const file = (name: string) => path.join(import.meta.dir, "accents", name);
const isWindows = process.platform === "win32";

test.skipIf(!has("python3", ["--version"]))("in Python and SQLite", () => {
  check("Python", client("python3", [file("client.py"), ROOT, dir, asked]));
  const kind = process.platform === "darwin" ? "dylib" : "so";
  const extension = isWindows ? "talonsearch_sqlite.dll" : `libtalonsearch_sqlite.${kind}`;
  const answers = client("python3", [file("sqlite.py"), path.join(RELEASE, extension), dir, asked]);
  expect(answers.searches?.filter((a) => a !== null).length).toBeGreaterThan(80);
  check("SQLite", answers);
});

test.skipIf(!has("php", ["-r", "exit(extension_loaded('FFI') ? 0 : 1);"]))("in PHP", () => {
  check("PHP", client("php", ["-d", "ffi.enable=true", file("client.php"), ROOT, dir, asked]));
});

test.skipIf(!has("go", ["version"]))(
  "in Go",
  () => {
    check("Go", client("go", ["run", ".", dir, asked], file("go")));
  },
  120_000,
);
