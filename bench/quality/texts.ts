// Reads the downloaded texts into collections and turns their words into numbers, so that the
// makers of searches can count and compare words quickly.
import fs from "node:fs";
import path from "node:path";
import { FORUMS } from "./download.ts";

export interface Doc {
  /** The ID in the data set, with the forum in front where there are several. */
  key: string;
  title: string;
  body: string;
  /** Forum number, from 1; 0 where the collection has no customers. */
  customer: number;
  year: number;
  /** What the authors wrote about the document in other words. It is not indexed. */
  summary: string[];
}

/** A search that people wrote and the documents that people judged to answer it. */
export interface Judged {
  text: string;
  customer: number;
  relevant: number[];
}

/** The words of all documents as numbers, in reading order, title first. */
export interface Words {
  text: string[];
  number: Map<string, number>;
  /** `tokens.subarray(start[d], start[d + 1])` are the words of document `d`. */
  tokens: Uint32Array;
  start: Uint32Array;
  /** Words in the title of each document. */
  titleLength: Uint32Array;
  /** The different words of each document, sorted, laid out like `tokens`. */
  distinct: Uint32Array;
  distinctStart: Uint32Array;
  /** Documents that contain each word. */
  docs: Uint32Array;
}

export interface Collection {
  name: string;
  docs: Doc[];
  judged: Judged[];
  words: Words;
}

/** Words as the engine splits them: runs of letters and digits, in lowercase. */
export function split(text: string): string[] {
  return text.toLowerCase().match(/[\p{L}\p{N}]+/gu) ?? [];
}

function number(docs: Doc[]): Words {
  const numbers = new Map<string, number>();
  const text: string[] = [];
  const tokens: number[] = [];
  const start = new Uint32Array(docs.length + 1);
  const titleLength = new Uint32Array(docs.length);
  const distinct: number[] = [];
  const distinctStart = new Uint32Array(docs.length + 1);
  const counts: number[] = [];
  const toNumber = (word: string) => {
    let n = numbers.get(word);
    if (n === undefined) {
      n = text.length;
      numbers.set(word, n);
      text.push(word);
      counts.push(0);
    }
    return n;
  };
  docs.forEach((doc, d) => {
    const title = split(doc.title).map(toNumber);
    const all = title.concat(split(doc.body).map(toNumber));
    titleLength[d] = title.length;
    for (const n of all) {
      tokens.push(n);
    }
    for (const n of Uint32Array.from(new Set(all)).sort()) {
      distinct.push(n);
      counts[n] = (counts[n] ?? 0) + 1;
    }
    start[d + 1] = tokens.length;
    distinctStart[d + 1] = distinct.length;
  });
  return {
    text,
    number: numbers,
    tokens: Uint32Array.from(tokens),
    start,
    titleLength,
    distinct: Uint32Array.from(distinct),
    distinctStart,
    docs: Uint32Array.from(counts),
  };
}

/** Whether document `d` contains the word with number `n`. */
export function contains(words: Words, d: number, n: number): boolean {
  let low = words.distinctStart[d] ?? 0;
  let high = (words.distinctStart[d + 1] ?? 0) - 1;
  while (low <= high) {
    const mid = (low + high) >> 1;
    const at = words.distinct[mid] ?? 0;
    if (at === n) {
      return true;
    }
    if (at < n) {
      low = mid + 1;
    } else {
      high = mid - 1;
    }
  }
  return false;
}

function lines(file: string): string[] {
  return fs.readFileSync(file, "utf8").split("\n").filter(Boolean);
}

interface BeirRow {
  _id: string;
  title?: string;
  text: string;
}

/**
 * Whether a text has all the words of a search in a row. Many posts name the question that they
 * repeat ("Possible Duplicate: ..."), which would give the answer away. Fewer than four words in a
 * row can be chance.
 */
function quotes(text: string, search: string[]): boolean {
  return search.length >= 4 && ` ${split(text).join(" ")} `.includes(` ${search.join(" ")} `);
}

/** Adds a collection in the BEIR layout: documents, searches and tab-separated judgments. */
function addBeir(
  folder: string,
  name: string,
  splits: string[],
  customer: number,
  into: { docs: Doc[]; judged: Judged[] },
): void {
  const prefix = customer > 0 ? `${name}/` : "";
  const place = new Map<string, number>();
  for (const line of lines(path.join(folder, `${name}-corpus.jsonl`))) {
    const row = JSON.parse(line) as BeirRow;
    place.set(row._id, into.docs.length);
    into.docs.push({
      key: prefix + row._id,
      title: row.title ?? "",
      body: row.text,
      customer,
      year: 0,
      summary: [],
    });
  }
  const relevant = new Map<string, number[]>();
  for (const part of splits) {
    for (const line of lines(path.join(folder, `${name}-${part}.tsv`)).slice(1)) {
      const [query = "", doc = "", score = "0"] = line.split("\t");
      const d = place.get(doc);
      if (Number(score) > 0 && d !== undefined) {
        const known = relevant.get(query);
        if (known) {
          known.push(d);
        } else {
          relevant.set(query, [d]);
        }
      }
    }
  }
  for (const line of lines(path.join(folder, `${name}-queries.jsonl`))) {
    const row = JSON.parse(line) as BeirRow;
    const docs = relevant.get(row._id);
    const quoted = split(row.text);
    if (
      docs &&
      !docs.some((d) => {
        const doc = into.docs[d];
        return quotes(doc?.title ?? "", quoted) || quotes(doc?.body ?? "", quoted);
      })
    ) {
      into.judged.push({ text: row.text, customer, relevant: docs });
    }
  }
}

interface Section {
  section_title: string;
  paragraphs: string[];
  subsections?: Section[];
}

interface Report {
  id: string;
  title: string;
  released_date: string | null;
  summary?: string[];
  highlight?: Section[];
  reports?: Section;
  report?: Section[];
}

function sectionText(s: Section): string[] {
  return [s.section_title, ...s.paragraphs, ...(s.subsections ?? []).flatMap(sectionText)];
}

export function readReports(folder: string): Collection {
  const docs = ["crs-test", "crs-valid", "gao-test", "gao-valid"].flatMap((part) =>
    lines(path.join(folder, `reports-${part}.jsonl`)).map((line) => {
      const row = JSON.parse(line) as Report;
      const sections = row.report ?? (row.reports ? [row.reports] : []);
      return {
        key: row.id,
        title: row.title,
        body: sections.flatMap(sectionText).filter(Boolean).join("\n"),
        customer: 0,
        year: Number(row.released_date?.slice(0, 4) ?? 0),
        summary: row.summary ?? (row.highlight ?? []).flatMap((s) => s.paragraphs),
      };
    }),
  );
  return { name: "reports", docs, judged: [], words: number(docs) };
}

export function readCollections(folder: string): Collection[] {
  const scifact = { docs: [] as Doc[], judged: [] as Judged[] };
  addBeir(folder, "scifact", ["train", "test"], 0, scifact);
  return [
    { name: "scifact", ...scifact, words: number(scifact.docs) },
    readForums(folder, FORUMS, "forums"),
    readReports(folder),
  ];
}

/** Some forums as one collection, in which each is a customer. */
export function readForums(folder: string, forums: readonly string[], name: string): Collection {
  const all = { docs: [] as Doc[], judged: [] as Judged[] };
  forums.forEach((forum, i) => addBeir(folder, forum, ["test"], i + 1, all));
  return { name, ...all, words: number(all.docs) };
}
