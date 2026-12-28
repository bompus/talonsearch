// Makes the searches of the comparison. No engine is asked, so every engine gets the same ones.
import { createHash } from "node:crypto";
import { makeSearches, rngFor, shuffled, type Search } from "../quality/searches.ts";
import { COMMON, family } from "../quality/spelling.ts";
import { contains, split, type Collection } from "../quality/texts.ts";
import type { Misspellings } from "./texts.ts";

/** A search with one word misspelled, and as it was meant. */
export interface Pair {
  typed: string;
  meant: string;
  /** Forum the search is limited to; 0 searches everything. */
  customer: number;
  relevant: number[];
}

export interface Searches {
  /** Words of a document, which is the right answer. */
  words: Pair[];
  /** Questions that people asked, with the answers that people marked. Forums only. */
  questions: Pair[];
  /** The same kind of question, but nothing is misspelled. */
  correct: Search[];
  /** A misspelled word and nothing else. */
  alone: { typed: string; meant: string }[];
  /** Real words of which no document has any form, so that every answer is a wrong one. */
  unknown: string[];
}

const MOST = 1000;

/** The settings of TalonSearch were chosen with the misspellings of the other words. */
export function isHeldOut(word: string): boolean {
  return (createHash("sha256").update(word).digest()[0] ?? 0) % 5 < 2;
}

export function searchesFor(c: Collection, { of, words }: Misspellings): Searches {
  // Most have no word of which there is a misspelling.
  const made = makeSearches(c, 5 * MOST);
  const docsWith = (word: string) => c.words.docs[c.words.number.get(word) ?? -1] ?? 0;
  const misspelled = (name: string, from: Search[]): Pair[] => {
    const rng = rngFor(`typos/${c.name}/${name}`);
    const pairs = from.flatMap((s) => {
      const text = split(s.text);
      const [meant] = shuffled(
        new Set(text.filter((w) => of.has(w) && !COMMON.has(w) && isHeldOut(w))),
        rng,
      );
      const [typed] = shuffled(of.get(meant ?? "") ?? [], rng);
      const n = c.words.number.get(typed ?? "");
      // A document that has the misspelling too would be found without any help.
      if (!typed || (n !== undefined && s.relevant.some((d) => contains(c.words, d, n)))) {
        return [];
      }
      const { customer, relevant } = s;
      const changed = text.map((w) => (w === meant ? typed : w)).join(" ");
      return [{ typed: changed, meant: text.join(" "), customer, relevant }];
    });
    return pairs.slice(0, MOST);
  };
  const rng = rngFor(`typos/${c.name}/alone`);
  const alone = [...of]
    .filter(([meant]) => isHeldOut(meant) && docsWith(meant) >= 2)
    .flatMap(([meant, wrong]) => wrong.map((typed) => ({ typed, meant })))
    .filter(({ typed }) => docsWith(typed) === 0);
  const wrong = new Set([...of.values()].flat());
  const unknown = [...words].filter(
    (w) => isHeldOut(w) && !wrong.has(w) && family(w).every((form) => docsWith(form) === 0),
  );
  const { words: some = [], title = [], body = [], passage = [], judged = [] } = made;
  return {
    words: misspelled("words", shuffled([...some, ...title, ...body, ...passage], rng)),
    questions: misspelled("questions", judged),
    correct: shuffled(judged, rng).slice(0, MOST),
    alone: shuffled(alone, rng).slice(0, MOST),
    unknown: shuffled(unknown, rng).slice(0, MOST),
  };
}
