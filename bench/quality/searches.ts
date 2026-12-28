// Makes searches from the texts. Nothing here asks the engine anything, so the same texts always
// give the same searches, whatever build is scored. README.md says where the makers are unfair.
import { COMMON, TYPOS, family, irregularForms, regularForms, typo } from "./spelling.ts";
import { contains, split, type Collection, type Words } from "./texts.ts";

export interface Search {
  text: string;
  /** The same search before one word was changed; its rank shows what the change costs. */
  unaltered?: string;
  /** Forum the search is limited to; 0 searches everything. */
  customer: number;
  /** Documents that answer it. */
  relevant: number[];
}

const PER_KIND = 500;
/** A word in more documents than this share is not typical for any of them. */
const TYPICAL_SHARE = 0.05;
/** Short words that people write joined to the word before them, as in `setup` and `login`. */
const PARTICLES = new Set(["up", "in", "out", "off", "on", "down", "over", "back"]);

type Rng = () => number;

/** The same numbers for the same name, so that a new kind leaves the others unchanged. */
export function rngFor(name: string): Rng {
  let s = 0x811c9dc5;
  for (const c of name) {
    s = Math.imul(s ^ (c.codePointAt(0) ?? 0), 0x01000193) >>> 0;
  }
  return () => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = Math.imul(s ^ (s >>> 15), 1 | s);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

export function shuffled<T>(items: Iterable<T>, rng: Rng): T[] {
  const out = [...items];
  for (let i = out.length - 1; i > 0; i--) {
    const j = Math.floor(rng() * (i + 1));
    const held = out[i] as T;
    out[i] = out[j] as T;
    out[j] = held;
  }
  return out;
}

const sameStart = (a: string, b: string) => a.slice(0, 5) === b.slice(0, 5);

class Maker {
  private readonly c: Collection;
  private readonly w: Words;
  /** Documents with enough words and no exact copy. */
  private readonly usable: number[];

  /** The most searches of a kind. */
  private readonly most: number;

  constructor(c: Collection, most: number) {
    this.c = c;
    this.most = most;
    this.w = c.words;
    const copies = new Map<string, number>();
    const texts = c.docs.map((doc) => Bun.hash(`${doc.title}\n${doc.body}`).toString());
    for (const t of texts) {
      copies.set(t, (copies.get(t) ?? 0) + 1);
    }
    this.usable = c.docs
      .map((_, d) => d)
      .filter((d) => this.length(d) >= 20 && copies.get(texts[d] ?? "") === 1);
  }

  private length(d: number): number {
    return (this.w.start[d + 1] ?? 0) - (this.w.start[d] ?? 0);
  }

  private wordsOf(d: number): Uint32Array {
    return this.w.tokens.subarray(this.w.start[d], this.w.start[d + 1]);
  }

  private docsWith(word: string): number {
    const n = this.w.number.get(word);
    return n === undefined ? 0 : (this.w.docs[n] ?? 0);
  }

  private has(d: number, word: string): boolean {
    const n = this.w.number.get(word);
    return n !== undefined && contains(this.w, d, n);
  }

  /** Neither rare enough to be unique nor so common that it says little. */
  private inBand(n: number): boolean {
    const word = this.w.text[n] ?? "";
    const docs = this.w.docs[n] ?? 0;
    return (
      docs >= 2 &&
      docs <= this.c.docs.length * TYPICAL_SHARE &&
      /^[a-z]{4,15}$/.test(word) &&
      !COMMON.has(word)
    );
  }

  private counts(tokens: Uint32Array): Map<number, number> {
    const counts = new Map<number, number>();
    for (const n of tokens) {
      counts.set(n, (counts.get(n) ?? 0) + 1);
    }
    return counts;
  }

  /** Words that document `d` repeats and that few other documents have. */
  private typical(d: number): string[] {
    return [...this.counts(this.wordsOf(d))]
      .filter(([n, times]) => times >= 2 && this.inBand(n))
      .map(([n]) => this.w.text[n] ?? "");
  }

  /** Up to `count` of the words, no two of them forms of one word. */
  private some(words: string[], count: number, rng: Rng, taken: string[] = []): string[] {
    const out: string[] = [];
    for (const word of shuffled(words, rng)) {
      if (out.length < count && ![...taken, ...out].some((o) => sameStart(o, word))) {
        out.push(word);
      }
    }
    return out;
  }

  /** The words in an order that is not the one in which the document first has them. */
  private otherOrder(d: number, words: string[], rng: Rng): string[] {
    const tokens = this.wordsOf(d);
    const first = (word: string) => tokens.indexOf(this.w.number.get(word) ?? -1);
    const inText = words.toSorted((a, b) => first(a) - first(b)).join(" ");
    let out = shuffled(words, rng);
    while (words.length > 1 && out.join(" ") === inText) {
      out = shuffled(words, rng);
    }
    return out;
  }

  /** Two to four typical words of the document, or `undefined` when it has too few. */
  private base(d: number, rng: Rng): string[] | undefined {
    const words = this.some(this.typical(d), 2 + Math.floor(rng() * 3), rng);
    return words.length >= 2 ? this.otherOrder(d, words, rng) : undefined;
  }

  /** Goes through the documents in random order until there are enough searches of a kind. */
  private collect(kind: string, make: (d: number, rng: Rng) => Search | undefined): Search[] {
    const rng = rngFor(`${this.c.name}/${kind}`);
    const out: Search[] = [];
    for (const d of shuffled(this.usable, rng)) {
      const search = make(d, rng);
      if (search) {
        out.push(search);
        if (out.length === this.most) {
          break;
        }
      }
    }
    return out;
  }

  /** A search for `d` with one of its words replaced by what `change` returns for it. */
  private changed(
    d: number,
    words: string[],
    rng: Rng,
    change: (word: string) => string | undefined,
  ): Search | undefined {
    for (const word of shuffled(words, rng)) {
      const other = change(word);
      if (other !== undefined) {
        return {
          text: words.map((w) => (w === word ? other : w)).join(" "),
          unaltered: words.join(" "),
          customer: 0,
          relevant: [d],
        };
      }
    }
    return undefined;
  }

  words(): Search[] {
    return this.collect("words", (d, rng) => {
      const words = this.base(d, rng);
      return words && { text: words.join(" "), customer: 0, relevant: [d] };
    });
  }

  /** Another form that the collection uses and the document does not. */
  private formFor(d: number, forms: string[], rng: Rng): string | undefined {
    return shuffled(forms, rng).find((f) => this.docsWith(f) >= 3 && !this.has(d, f));
  }

  form(): Search[] {
    return this.collect("form", (d, rng) => {
      const words = this.base(d, rng);
      return words && this.changed(d, words, rng, (w) => this.formFor(d, regularForms(w), rng));
    });
  }

  formIrregular(): Search[] {
    return this.collect("form_irregular", (d, rng) => {
      const known = this.counts(this.wordsOf(d));
      const [word] = this.some(
        [...known.keys()]
          .map((n) => this.w.text[n] ?? "")
          .filter((t) => this.formFor(d, irregularForms(t), rng) !== undefined),
        1,
        rng,
      );
      const rest = word && this.some(this.typical(d), 1 + Math.floor(rng() * 2), rng, [word]);
      if (!word || !rest || rest.length === 0) {
        return undefined;
      }
      const words = this.otherOrder(d, [word, ...rest], rng);
      return this.changed(d, words, rng, (w) =>
        w === word ? this.formFor(d, irregularForms(w), rng) : undefined,
      );
    });
  }

  /** Up to `keep` random documents for each word. */
  private sampleDocs(words: Iterable<string>, keep: number, rng: Rng): Map<string, number[]> {
    const slot = new Int32Array(this.w.text.length).fill(-1);
    const names: string[] = [];
    for (const word of new Set(words)) {
      const n = this.w.number.get(word);
      if (n !== undefined) {
        slot[n] = names.length;
        names.push(word);
      }
    }
    const found: number[][] = names.map(() => []);
    const seen = new Uint32Array(names.length);
    for (let d = 0; d < this.c.docs.length; d++) {
      const end = this.w.distinctStart[d + 1] ?? 0;
      for (let i = this.w.distinctStart[d] ?? 0; i < end; i++) {
        const s = slot[this.w.distinct[i] ?? 0] ?? -1;
        const list = found[s];
        if (list) {
          const nth = (seen[s] = (seen[s] ?? 0) + 1);
          if (list.length < keep) {
            list.push(d);
          } else {
            const at = Math.floor(rng() * nth);
            if (at < keep) {
              list[at] = d;
            }
          }
        }
      }
    }
    return new Map(names.map((name, i) => [name, found[i] ?? []]));
  }

  /** The added word comes from another document that shares a word of the search. */
  extra(): Search[] {
    const bases = this.words();
    const rng = rngFor(`${this.c.name}/extra`);
    const near = this.sampleDocs(
      bases.flatMap((b) => b.text.split(" ")),
      8,
      rng,
    );
    return bases.flatMap((b) => {
      const [d = 0] = b.relevant;
      const words = b.text.split(" ");
      const starts = new Set(Array.from(this.wordsOf(d), (n) => this.w.text[n]?.slice(0, 5)));
      for (const other of shuffled(
        words.flatMap((w) => near.get(w) ?? []),
        rng,
      )) {
        const [added] = this.some(
          this.typical(other).filter((w) => !starts.has(w.slice(0, 5))),
          1,
          rng,
        );
        if (added && other !== d) {
          const at = Math.floor(rng() * (words.length + 1));
          return [{ ...b, text: words.toSpliced(at, 0, added).join(" "), unaltered: b.text }];
        }
      }
      return [];
    });
  }

  /** A typo after the first letter that does not give another usual word. */
  private mistyped(d: number, word: string, rng: Rng): string | undefined {
    if (word.length < 5) {
      return undefined;
    }
    for (const kind of shuffled(TYPOS, rng)) {
      const at = 1 + Math.floor(rng() * (word.length - 1));
      const wrong = typo(word, kind, at, Math.floor(rng() * 6));
      if (
        wrong !== undefined &&
        wrong !== word &&
        !this.has(d, wrong) &&
        this.docsWith(wrong) <= this.docsWith(word) / 10
      ) {
        return wrong;
      }
    }
    return undefined;
  }

  typo(): Search[] {
    return this.collect("typo", (d, rng) => {
      const words = this.base(d, rng);
      return words && this.changed(d, words, rng, (w) => this.mistyped(d, w, rng));
    });
  }

  /** One mistyped word with `~1`; every document with a form of the word that was meant is right. */
  typoAlone(): Search[] {
    const rare = (word: string) => family(word).reduce((sum, f) => sum + this.docsWith(f), 0) <= 10;
    const meant: string[] = [];
    const searches = this.collect("typo_alone", (d, rng) => {
      const [word] = this.some(this.typical(d).filter(rare), 1, rng);
      const wrong = word && this.mistyped(d, word, rng);
      if (!word || !wrong) {
        return undefined;
      }
      meant.push(word);
      return { text: `${wrong}~1`, unaltered: word, customer: 0, relevant: [d] };
    });
    const docs = this.sampleDocs(meant.flatMap(family), 10, rngFor("typo_alone"));
    return searches.map((s, i) => ({
      ...s,
      relevant: [...new Set(family(meant[i] ?? "").flatMap((f) => docs.get(f) ?? []))],
    }));
  }

  /** Two or three words of the title, and as many words of the same document's body alone. */
  titleAndBody(): { title: Search[]; body: Search[] } {
    const body: Search[] = [];
    const title = this.collect("title", (d, rng) => {
      const at = (this.w.start[d] ?? 0) + (this.w.titleLength[d] ?? 0);
      const inTitle = new Set(this.w.tokens.subarray(this.w.start[d], at));
      const names = (numbers: Iterable<number>) =>
        [...new Set(numbers)].filter((n) => this.inBand(n)).map((n) => this.w.text[n] ?? "");
      const titleStarts = new Set([...inTitle].map((n) => this.w.text[n]?.slice(0, 5)));
      const count = 2 + Math.floor(rng() * 2);
      const a = this.some(names(inTitle), count, rng);
      const b = this.some(
        names(this.w.tokens.subarray(at, this.w.start[d + 1])).filter(
          (w) => !titleStarts.has(w.slice(0, 5)),
        ),
        count,
        rng,
      );
      if (a.length < 2 || b.length < a.length) {
        return undefined;
      }
      const search = (words: string[]) => ({
        text: this.otherOrder(d, words, rng).join(" "),
        customer: 0,
        relevant: [d],
      });
      body.push(search(b.slice(0, a.length)));
      return search(a);
    });
    return { title, body };
  }

  /** Three words from 30 running words, each at most twice in the document. */
  passage(): Search[] {
    return this.collect("passage", (d, rng) => {
      const tokens = this.wordsOf(d);
      const title = this.w.titleLength[d] ?? 0;
      if (tokens.length - title < 100) {
        return undefined;
      }
      const counts = this.counts(tokens);
      for (let i = 0; i < 20; i++) {
        const at = title + Math.floor(rng() * (tokens.length - title - 30));
        const words = [...new Set(tokens.subarray(at, at + 30))]
          .filter((n) => (counts.get(n) ?? 0) <= 2 && this.inBand(n))
          .map((n) => this.w.text[n] ?? "");
        const three = this.some(words, 3, rng);
        if (three.length === 3) {
          return { text: three.join(" "), customer: 0, relevant: [d] };
        }
      }
      return undefined;
    });
  }

  /** Words that the collection writes both joined and apart, one search for each and direction. */
  joinedAndApart(): { joined: Search[]; apart: Search[] } {
    const { text, number, tokens, start, titleLength } = this.w;
    const joins = new Map<number, number>();
    const isFirst = new Uint8Array(text.length);
    text.forEach((word, n) => {
      if ((this.w.docs[n] ?? 0) < 3 || !/^[a-z]{5,}$/.test(word)) {
        return;
      }
      for (let i = 3; i <= word.length - 2; i++) {
        const [a, b] = [word.slice(0, i), word.slice(i)];
        const [na, nb] = [number.get(a), number.get(b)];
        const usual = PARTICLES.has(b) || (b.length >= 3 && !COMMON.has(b));
        if (na !== undefined && nb !== undefined && usual && !COMMON.has(a)) {
          joins.set(na * text.length + nb, n);
          isFirst[na] = 1;
        }
      }
    });
    const apartIn = new Map<number, Set<number>>();
    for (let d = 0; d < this.c.docs.length; d++) {
      const from = start[d] ?? 0;
      const bodyAt = from + (titleLength[d] ?? 0);
      for (let i = from + 1; i < (start[d + 1] ?? 0); i++) {
        const a = tokens[i - 1] ?? 0;
        if (isFirst[a] === 1 && i !== bodyAt) {
          const key = a * text.length + (tokens[i] ?? 0);
          if (joins.has(key)) {
            const docs = apartIn.get(key);
            if (docs) {
              docs.add(d);
            } else {
              apartIn.set(key, new Set([d]));
            }
          }
        }
      }
    }
    const rng = rngFor(`${this.c.name}/joined`);
    const usable = new Set(this.usable);
    const pairs = shuffled(
      [...apartIn].filter(([, docs]) => docs.size >= 3),
      rng,
    );
    const joinedIn = this.sampleDocs(
      pairs.map(([key]) => text[joins.get(key) ?? 0] ?? ""),
      50,
      rng,
    );
    const out = { joined: [] as Search[], apart: [] as Search[] };
    /** `is` as the document writes it, `asked` as the search does. */
    const add = (list: Search[], docs: number[], is: string, asked: string) => {
      for (const d of list.length < this.most ? shuffled(docs, rng) : []) {
        const parts = [...split(is), ...split(asked)];
        const rest = this.some(this.typical(d), 1 + Math.floor(rng() * 2), rng, parts);
        if (rest.length > 0) {
          const words = shuffled([is, ...rest], rng);
          list.push({
            text: words.map((w) => (w === is ? asked : w)).join(" "),
            unaltered: words.join(" "),
            customer: 0,
            relevant: [d],
          });
          return;
        }
      }
    };
    for (const [key, apart] of pairs) {
      const n = joins.get(key) ?? 0;
      const joined = text[n] ?? "";
      const a = text[Math.floor(key / text.length)] ?? "";
      const b = text[key % text.length] ?? "";
      const separate = `${a}${rng() < 0.5 ? "-" : " "}${b}`;
      const onlyApart = [...apart].filter((d) => usable.has(d) && !contains(this.w, d, n));
      const onlyJoined = (joinedIn.get(joined) ?? []).filter((d) => usable.has(d) && !apart.has(d));
      add(out.joined, onlyApart, separate, joined);
      add(out.apart, onlyJoined, joined, separate);
    }
    return out;
  }

  /**
   * Searches of one customer. `rare` has a word that few of the customer's documents have and many
   * of the others, `common` the opposite. The other words are as usual here as elsewhere.
   */
  customers(): { rare: Search[]; common: Search[] } {
    const count = Math.max(...this.c.docs.map((doc) => doc.customer)) + 1;
    const local = Array.from({ length: count }, () => new Uint32Array(this.w.text.length));
    const size = new Uint32Array(count);
    this.c.docs.forEach((doc, d) => {
      size[doc.customer] = (size[doc.customer] ?? 0) + 1;
      const into = local[doc.customer];
      const end = this.w.distinctStart[d + 1] ?? 0;
      for (let i = this.w.distinctStart[d] ?? 0; into && i < end; i++) {
        const n = this.w.distinct[i] ?? 0;
        into[n] = (into[n] ?? 0) + 1;
      }
    });
    const make = (kind: string, isOdd: (here: number, all: number) => boolean) =>
      this.collect(kind, (d, rng) => {
        const customer = this.c.docs[d]?.customer ?? 0;
        const odd: string[] = [];
        const usual: string[] = [];
        for (const n of this.counts(this.wordsOf(d)).keys()) {
          const word = this.w.text[n] ?? "";
          if (!/^[a-z]{4,15}$/.test(word) || COMMON.has(word)) {
            continue;
          }
          const here = (local[customer]?.[n] ?? 0) / (size[customer] ?? 1);
          const all = (this.w.docs[n] ?? 0) / this.c.docs.length;
          if (isOdd(here, all)) {
            odd.push(word);
          } else if (this.inBand(n) && here > all / 2 && here < all * 2) {
            usual.push(word);
          }
        }
        const one = this.some(odd, 1, rng);
        const rest = this.some(usual, 1 + Math.floor(rng() * 2), rng, one);
        return one.length > 0 && rest.length > 0
          ? {
              text: this.otherOrder(d, [...one, ...rest], rng).join(" "),
              customer,
              relevant: [d],
            }
          : undefined;
      });
    return {
      rare: make("customer_rare", (here, all) => all >= 0.005 && here <= all / 4),
      common: make("customer_common", (here, all) => here >= 0.03 && here >= all * 4),
    };
  }

  /** A sentence of the authors' own summary, unless the document has six words of it in a row. */
  summary(): Search[] {
    const runs = (words: string[]) => words.slice(5).map((_, i) => words.slice(i, i + 6).join(" "));
    return this.collect("summary", (d, rng) => {
      const doc = this.c.docs[d];
      const sentences = (doc?.summary ?? [])
        .flatMap((p) => p.split(/(?<=[.!?])\s+(?=[A-Z])/))
        .filter((s) => {
          const words = split(s);
          const telling = words.filter((w) => this.inBand(this.w.number.get(w) ?? -1));
          return words.length >= 8 && words.length <= 30 && telling.length >= 3;
        });
      if (!doc || sentences.length === 0) {
        return undefined;
      }
      const known = new Set([doc.title, doc.body].flatMap((text) => runs(split(text))));
      const own = shuffled(sentences, rng).find((s) => !runs(split(s)).some((r) => known.has(r)));
      return own ? { text: split(own).join(" "), customer: 0, relevant: [d] } : undefined;
    });
  }
}

/** Every kind of search for a collection, by name. */
export function makeSearches(c: Collection, most = PER_KIND): Record<string, Search[]> {
  const m = new Maker(c, most);
  const { title, body } = m.titleAndBody();
  const { joined, apart } = m.joinedAndApart();
  const hasCustomers = c.docs.some((d) => d.customer > 0);
  const customers = hasCustomers ? m.customers() : undefined;
  const kinds: Record<string, Search[]> = {
    // Only the words, because every other sign would be read as query syntax.
    judged: c.judged.map((j) => ({ ...j, text: split(j.text).join(" ") })),
    summary: m.summary(),
    words: m.words(),
    form: m.form(),
    form_irregular: m.formIrregular(),
    extra: m.extra(),
    typo: m.typo(),
    typo_alone: m.typoAlone(),
    title,
    body,
    passage: m.passage(),
    joined,
    apart,
    ...(customers && { customer_rare: customers.rare, customer_common: customers.common }),
  };
  return Object.fromEntries(Object.entries(kinds).filter(([, list]) => list.length > 0));
}
