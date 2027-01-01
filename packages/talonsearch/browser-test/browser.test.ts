import { afterAll, afterEach, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import type { Browser, BrowserContext, Page } from "playwright-core";
import type * as Package from "../src/browser.ts";
import type { TalonIndex } from "../src/http.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { AnyDoc, DocId, IndexSchema, SimpleSearchOptions } from "../src/types.ts";
import { launch, serve, wanted } from "./browsers.ts";

type Index = Package.TalonBrowserIndex<AnyDoc, DocId>;
type Failure = Error & { code?: string };
type Class = typeof Package.TalonBrowserIndex;

declare global {
  interface Window {
    T: Class;
    index: Index;
    /** The code of the error that a call ends with, or what it resolves to. */
    codeOf(call: Promise<unknown>): Promise<unknown>;
    /** The fault that a worker under `/faulty/` has from now on. */
    fault(name: string): Promise<void>;
  }
}

const PRODUCTS: IndexSchema = {
  fields: {
    name: "title",
    sku: "code",
    text: "html",
    shop: "customer",
    brand: "text filter",
    price: "number",
    made: "date",
    image: "keep",
  },
  typed_words_first: true,
  synonyms: [["mug", "cup"]],
};

/** Every call of an index, whose answers have to be those of the native client. */
async function everyCall(index: Pick<TalonIndex<AnyDoc, DocId>, keyof Index & keyof TalonIndex>) {
  const answers: Record<string, unknown> = {};
  const docs = Array.from({ length: 300 }, (_, i) => ({
    id: i + 1,
    name: ["Enamel mug", "Steel mug", "Camping stove", "Wool blanket"][i % 4] + ` ${i % 7}`,
    sku: `AB-${1000 + i}`,
    text: `<p>Light and <b>hard</b> to break, number ${i}${"; it keeps coffee hot".repeat(i % 3)}</p>`,
    shop: i % 3,
    brand: i % 5 === 0 ? ["Acme", "Ünited"] : "Acme",
    price: i / 4,
    made: new Date(Date.UTC(2026, i % 12, 1 + (i % 28))),
    image: null,
  }));
  const failure = (call: () => unknown): Promise<string> =>
    Promise.resolve()
      .then(call)
      .then(
        () => "no error",
        (e: unknown) => {
          const { name, code, message } = e as Failure;
          return `${name} ${code}: ${message}`;
        },
      );
  answers["upsert many"] = await index.upsert(docs);
  answers["upsert one"] = await index.upsert({ id: 1000, name: "Späte Tasse", shop: 1 });
  answers["upsert a generator"] = await index.upsert(
    (function* () {
      yield { id: 1001, name: "Tent", shop: 1 };
      yield { id: 1002, name: "Large tent", shop: 2 };
    })(),
  );
  answers["update one"] = await index.update(1, { price: 99, brand: null });
  answers["update many"] = await index.update([
    { id: 2, price: 98 },
    { id: 5000, price: 1 },
  ]);
  answers["update none"] = await index.update(5001, { price: 1 });
  answers["delete"] = [await index.delete(1002), await index.delete([3, 4, 6000])];
  answers["getDoc"] = [await index.getDoc(1), await index.getDoc(3)];
  answers["getDocs"] = await index.getDocs([2, 3, 1000]);
  const searches: [string, SimpleSearchOptions][] = [
    ["mug", {}],
    ["steel cup", { typed_words_first: false, limit: 5, highlight: true, include_docs: true }],
    ["*", { filter: { shop: 1, price: { min: 3, max: 20 } }, sort: ["-price", "id"], limit: 7 }],
    ["hard", { facets: ["brand", { field: "made", every: "quarter" }], need_exact_total: true }],
    ["blankte", { allow_typos: true }],
    ["blanekt", { suggest_spelling: true, explain: true }],
    ["ab-10*", { weights: { name: 1 }, offset: 3 }],
    ['"keeps coffee" -stove', { filter: { brand: { not: "Ünited" } }, limit: 40 }],
    ["*mel OR tasse", { exclude_terms: ["4"] }],
    ["zebra", { explain: true }],
  ];
  for (const [q, options] of searches) {
    answers[`search ${q}`] = await index.search(q, options);
  }
  answers["searchStructured"] = await index.searchStructured({
    query: { kind: "phrase", terms: ["enamel", "mug"] },
    limit: 3,
  });
  answers["msearch"] = await index.msearch([
    { q: "tent" },
    { query: { kind: "prefix", prefix: "wo" }, limit: 2 },
  ]);
  const ids = await index.searchIds("stove", { filter: { shop: [0, 2] } });
  answers["searchIds"] = { ...ids, ids: [...ids.ids] };
  answers["complete"] = await index.complete("hot en", { filter: { shop: 1 } });
  answers["sync part"] = await index.sync([{ id: 1000, name: "Neue Tasse", shop: 1 }], {
    filter: { shop: 1 },
  });
  answers["sync all"] = await index.sync([...docs.slice(0, 50), { id: 7, name: "Mug", shop: 0 }]);
  answers["after sync"] = await index.search("mug", { limit: 100, include_docs: true });
  answers["errors"] = [
    await failure(() => index.search("mug", { filtr: {} } as object)),
    await failure(() => index.search("mug", { filter: { shp: 1 } })),
    await failure(() => index.search("mug", { filter: { shop: undefined } })),
    await failure(() => index.upsert({ id: -1 })),
    await failure(() => index.upsert({ id: 9, colour: "red" })),
    await failure(() => index.sync([])),
    await failure(() => index.sync([{ id: 1, shop: 2 }], { filter: { shop: 1 } })),
    await failure(() => index.searchIds("mug", { limit: -1 })),
    await failure(() => index.searchIds("mug", { filter: { shp: 1 } })),
  ];
  answers["documents"] = (await index.stats()).documents;
  answers["empty sync"] = await index.sync([], { allowEmpty: true });
  return answers;
}

const dirs: string[] = [];

function buildBundle(schema: IndexSchema | undefined, docs: AnyDoc[]): Uint8Array<ArrayBuffer> {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_browser_bundle_"));
  dirs.push(dir);
  const idx = TalonNativeIndex.createEmpty<AnyDoc, DocId>(path.join(dir, "index"), { schema });
  idx.upsert(docs);
  const bundlePath = path.join(dir, "index.tsb");
  idx.writeBundle(bundlePath);
  idx.close();
  const raw = fs.readFileSync(bundlePath);
  return new Uint8Array(raw.buffer.slice(raw.byteOffset, raw.byteOffset + raw.byteLength));
}

const BUNDLE_DOCS: AnyDoc[] = Array.from({ length: 120 }, (_, i) => ({
  id: i + 1,
  name: ["Enamel mug", "Steel mug", "Camping stove", "Wool blanket"][i % 4] + ` ${i % 7}`,
  sku: `AB-${1000 + i}`,
  text: `<p>Light and <b>hard</b> to break, number ${i}${"; it keeps coffee hot".repeat(i % 3)}</p>`,
  shop: i % 3,
  brand: i % 5 === 0 ? ["Acme", "Ünited"] : "Acme",
  price: i / 4,
  made: new Date(Date.UTC(2026, i % 12, 1 + (i % 28))),
  image: `/img/${i}.png`,
}));

const PRODUCTS_BUNDLE = buildBundle(PRODUCTS, BUNDLE_DOCS);
const TEXT_ID_BUNDLE = buildBundle({ fields: { slug: "text_id", name: "title", body: "text" } }, [
  { slug: "guides/start", name: "Getting Started", body: "Zero re-indexing offline bundle" },
  { slug: "guides/ümlaut", name: "Browser Bundle", body: "Fast static docs search" },
]);
const GERMAN_BUNDLE = buildBundle({ language: "german" }, [
  { id: 1, title: "Häuser und Gärten", body: "Größere Städte" },
]);
const JAPANESE_BUNDLE = buildBundle(undefined, [{ id: 1, title: "東京タワー" }]);
const CORRUPT_BUNDLE = (() => {
  const copy = PRODUCTS_BUNDLE.slice();
  copy[copy.length - 1] = (copy.at(-1) ?? 0) ^ 0xff;
  return copy;
})();

const guide = fs.readFileSync(path.resolve(import.meta.dir, "../../../docs/browser.md"), "utf8");
const example = /^```ts\n([\s\S]*?)^```$/m.exec(guide)?.[1] ?? "";
const site = serve({
  "/calls.js": `export default ${everyCall.toString()}`,
  "/example.js": new Bun.Transpiler({ loader: "ts" })
    .transformSync(`${example}\nexport { documents, hits };`)
    .replace("talonsearch/browser", "/dist/browser.js"),
  "/products.json": JSON.stringify([
    { id: 1, name: "Enamel mug", brand: "Acme", price: 12.5 },
    { id: 2, name: "Enamel mug, large", brand: "Acme", price: 25 },
  ]),
  "/products.tsb": PRODUCTS_BUNDLE,
  "/text-ids.tsb": TEXT_ID_BUNDLE,
  "/german.tsb": GERMAN_BUNDLE,
  "/japanese.tsb": JAPANESE_BUNDLE,
  "/corrupt.tsb": CORRUPT_BUNDLE,
});
afterAll(() => {
  site.stop();
  for (const dir of dirs) {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

function native(schema?: IndexSchema) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_browser_"));
  dirs.push(dir);
  return TalonNativeIndex.createEmpty<AnyDoc, DocId>(path.join(dir, "index"), { schema });
}

describe.each(wanted)("%s", (name) => {
  let browser: Browser;
  let context: BrowserContext | undefined;
  const errors: string[] = [];

  beforeAll(async () => {
    browser = await launch(name);
  });
  afterAll(() => browser.close());
  afterEach(async () => {
    await context?.close();
    context = undefined;
    expect(errors.splice(0)).toEqual([]);
  });

  async function tab(folder = "dist"): Promise<Page> {
    context ??= await browser.newContext();
    const page = await context.newPage();
    page.on("pageerror", (e) => errors.push(String(e)));
    await page.goto(`${site.url}/`);
    await page.evaluate(async (folder) => {
      const file = `/${folder}/browser.js`;
      window.T = ((await import(file)) as typeof Package).TalonBrowserIndex;
      window.codeOf = (call) => call.catch((e: unknown) => (e as Failure).code);
      window.fault = (name) =>
        new Promise((resolve) => {
          const orders = new BroadcastChannel("faults");
          orders.onmessage = () => resolve(orders.close());
          orders.postMessage(name);
        });
    }, folder);
    return page;
  }

  /** A tab with the index `kept` open. */
  async function kept(folder?: string, schema: IndexSchema | null = PRODUCTS): Promise<Page> {
    const page = await tab(folder);
    await page.evaluate(
      async (options) => {
        window.index = (await window.T.openOrCreate("kept", options)) as unknown as Index;
      },
      schema ? { schema } : {},
    );
    return page;
  }

  const documents = (page: Page): Promise<number> =>
    page.evaluate(async () => (await window.index.stats()).documents);

  /** How many entries the storage has, and the number of bytes in them. */
  const stored = (page: Page): Promise<[number, number]> =>
    page.evaluate(async () => {
      const wait = <T>(request: IDBRequest<T>): Promise<T> =>
        new Promise((resolve) => (request.onsuccess = () => resolve(request.result)));
      const db = await wait(indexedDB.open("talonsearch:kept"));
      const all = await wait(
        db.transaction("entries").objectStore("entries").getAll() as IDBRequest<Uint8Array[]>,
      );
      db.close();
      return [all.length, all.reduce((sum, entry) => sum + entry.length, 0)];
    });

  test.each([
    ["in memory", undefined],
    ["kept", "every-call"],
  ])("answers every call as the native client does, %s", async (_, name) => {
    const page = await tab();
    const found = await page.evaluate(
      async ([file, schema, name]) => {
        const T = window.T;
        const index = await (name ? T.openOrCreate(name, { schema }) : T.createEmpty({ schema }));
        const calls = (await import(file)) as { default: typeof everyCall };
        return JSON.stringify(await calls.default(index as never));
      },
      ["/calls.js", PRODUCTS, name] as const,
    );
    const index = native(PRODUCTS);
    const expected = await everyCall(index as never);
    index.close();
    // Bun reads scores as numbers, not from text, so they have more digits.
    const parse = (text: string) =>
      JSON.parse(text, (key, value: unknown) =>
        key === "score" ? Math.fround(value as number) : value,
      ) as Record<string, unknown>;
    const answers = parse(found);
    for (const [call, answer] of Object.entries(parse(JSON.stringify(expected)))) {
      expect({ call, answer: answers[call] }).toEqual({ call, answer });
    }
  });

  test("runs the example of the guide, twice", async () => {
    for (const before of [0, 2]) {
      const page = await tab();
      const found = await page.evaluate(async (file) => {
        const { documents, hits } = (await import(file)) as {
          documents: number;
          hits: { id: number }[];
        };
        return { documents, ids: hits.map((hit) => hit.id) };
      }, "/example.js");
      expect(found).toEqual({ documents: before, ids: [1] });
    }
  });

  test("has text IDs, and an index without settings", async () => {
    const page = await tab();
    expect(
      await page.evaluate(async () => {
        const texts = await window.T.openOrCreate("texts", {
          schema: { fields: { slug: "text_id", name: "title" } },
        });
        await texts.upsert([
          { slug: "a/b", name: "Mug" },
          { slug: "ü", name: "Blue mug" },
        ]);
        await texts.sync([{ slug: "ü", name: "Blue mug" }]);
        texts.close();
        const again = await window.T.openOrCreate<{ slug: string }, string>("texts");
        const plain = await window.T.createEmpty();
        await plain.upsert({ id: 7, title: "Travel", body: "Book early" });
        return [
          (await again.searchIds("mug")).ids,
          await again.getDoc("a/b"),
          await again.getDoc("ü"),
          (await plain.search("books")).hits.map((hit) => hit.id),
        ] as unknown[];
      }),
    ).toEqual([["ü"], null, { slug: "ü", name: "Blue mug" }, [7]]);
  });

  test("finds the same at the next visit", async () => {
    let page = await kept();
    const searched = () =>
      page.evaluate(async () => {
        const answers = [];
        for (const q of ["mug", "camping OR hard", "ab-101*"]) {
          answers.push(await window.index.search(q, { limit: 50, include_docs: true }));
        }
        return answers;
      });
    await page.evaluate(async () => {
      const doc = (id: number, word: string) => ({
        id,
        name: `${word} mug`,
        sku: `AB-${id}`,
        text: "<p>hard</p>",
        shop: id % 2,
        made: "2026-03-01",
      });
      const range = (from: number, to: number, word: string) =>
        Array.from({ length: to - from }, (_, i) => doc(from + i, word));
      await window.index.upsert(range(1000, 1100, "Steel"));
      await window.index.update(range(1000, 1010, "Camping"));
      await window.index.delete([1020, 1021]);
      await window.index.sync(range(1000, 1050, "Steel"), { filter: { shop: 1 } }).catch(() => {});
      await window.index.sync([...range(1000, 1050, "Steel"), ...range(2000, 2010, "Blue")]);
      await window.index.persist();
    });
    const before = await searched();
    expect(before[0]?.total_hits).toBe(60);
    await page.close();
    page = await kept(undefined, null);
    expect(await searched()).toEqual(before);
  });

  test("two tabs write at once, and lose nothing", async () => {
    const tabs = [await kept(), await kept()];
    await tabs[0]?.evaluate(() => window.index.upsert({ id: 1, name: "Mug", price: 0 }));
    await Promise.all(
      tabs.map((page, i) =>
        page.evaluate(async (i) => {
          const calls: Promise<unknown>[] = [];
          for (let n = 1; n <= 40; n++) {
            calls.push(window.index.upsert({ id: 1000 * (i + 1) + n, name: `Tent ${n}` }));
            // Each changes another field of one document.
            calls.push(window.index.update(1, i === 0 ? { price: n } : { sku: `S-${n}` }));
          }
          await Promise.all(calls);
        }, i),
      ),
    );
    // A write takes in what the others wrote.
    for (const page of [...tabs, await kept()]) {
      await page.evaluate(() => window.index.update(1, { brand: "Acme" }));
      expect(await documents(page)).toBe(81);
      expect(await page.evaluate(() => window.index.getDoc(1))).toEqual({
        id: 1,
        name: "Mug",
        price: 40,
        sku: "S-40",
        brand: "Acme",
      });
    }
  });

  test("a tab that only searches follows the others", async () => {
    const [writer, reader] = [await kept(), await kept()];
    await writer.evaluate(() => window.index.upsert({ id: 1, name: "Mug" }));
    await reader.evaluate(async () => {
      while ((await window.index.search("mug")).total_hits === 0) {
        await new Promise((resolve) => setTimeout(resolve, 5));
      }
    });
    await writer.evaluate(() => window.index.delete(1));
    await reader.evaluate(async () => {
      while ((await window.index.search("mug")).total_hits > 0) {
        await new Promise((resolve) => setTimeout(resolve, 5));
      }
    });
  });

  test("a save that is cut off leaves nothing of it", async () => {
    let cut = 0;
    let page = await kept();
    let before = 0;
    for (const wait of [0, 5, 10, 20, 40, 80, 160, 320]) {
      const other = await kept();
      const ended = page.evaluate(
        ([wait]) => {
          const docs = Array.from({ length: 4000 }, (_, i) => ({
            id: (wait + 1) * 10_000 + i,
            name: `Mug ${wait}`,
            text: "Light and hard to break ".repeat(20),
          }));
          void window.index.upsert(docs);
        },
        [wait] as const,
      );
      await ended;
      await Bun.sleep(wait);
      await page.close();
      page = other;
      await other.evaluate(() => window.index.upsert({ id: 1, name: "Next" }));
      const after = (await documents(other)) - 1;
      expect([before, before + 4000]).toContain(after);
      cut += after === before ? 1 : 0;
      before = after;
    }
    // Otherwise this has shown nothing.
    expect(cut).toBeGreaterThan(0);
    const last = await kept();
    expect(await documents(last)).toBe(before + 1);
  });

  test("a full storage refuses a write whole, and the index goes on", async () => {
    const page = await kept("faulty");
    const other = await kept();
    await page.evaluate(() => window.index.upsert({ id: 1, name: "Mug" }));
    expect(
      await page.evaluate(async () => {
        await window.fault("full");
        const codes = [
          await window.codeOf(window.index.upsert({ id: 2, name: "Mug" })),
          await window.codeOf(window.index.update(1, { name: "Tent" })),
          await window.codeOf(window.index.sync([{ id: 3, name: "Mug" }])),
          await window.codeOf(window.index.delete(1)),
        ];
        const found = await window.index.searchIds("mug");
        await window.fault("");
        return [...codes, [...found.ids], await window.index.upsert({ id: 4, name: "Mug" })];
      }),
    ).toEqual([...Array(4).fill("storage_full"), [1], 1]);
    await other.evaluate(() => window.index.upsert({ id: 5, name: "Mug" }));
    expect(await documents(other)).toBe(3);
  });

  // The others have no way to set a limit.
  test.skipIf(name !== "chromium")("a storage that is really full", async () => {
    const page = await tab();
    const devtools = await page.context().newCDPSession(page);
    const limit = { origin: site.url, quotaSize: 6 << 20 };
    await devtools.send("Storage.overrideQuotaForOrigin", limit);
    expect(
      await page.evaluate(async () => {
        const index = await window.T.openOrCreate("large");
        const docs = (from: number) =>
          Array.from({ length: 500 }, (_, i) => ({
            id: from + i,
            // Random, as the browser can pack texts.
            body: Array.from(crypto.getRandomValues(new Uint32Array(200)), (n) =>
              n.toString(36),
            ).join(" "),
          }));
        let written = 0;
        for (; written < 40_000; written += 500) {
          const answer = await window.codeOf(index.upsert(docs(written)));
          if (answer !== 500) {
            const { documents } = await index.stats();
            index.close();
            const again = await window.T.openOrCreate("large");
            return [answer, documents === written, (await again.stats()).documents === written];
          }
        }
        return ["never full"];
      }),
    ).toEqual(["storage_full", true, true]);
  });

  test("an engine that ends is started again, with what is kept", async () => {
    const page = await kept("faulty");
    expect(
      await page.evaluate(async () => {
        await window.index.upsert({ id: 1, name: "Mug" });
        const out: unknown[] = [];
        await window.fault("run");
        out.push(
          await Promise.all([
            window.codeOf(window.index.search("mug")),
            window.index.search("mug").then((r) => r.total_hits),
          ]),
        );
        await window.fault("run");
        out.push(await window.codeOf(window.index.upsert({ id: 2, name: "Mug" })));
        await window.fault("search_ids");
        out.push(await window.codeOf(window.index.searchIds("mug")));
        out.push([...(await window.index.searchIds("mug")).ids]);
        out.push(await window.index.upsert({ id: 3, name: "Mug" }));
        window.index.close();
        // Without storage, nothing can bring its documents back.
        const memory = await window.T.createEmpty();
        await memory.upsert({ id: 1, title: "Mug" });
        await window.fault("run");
        out.push(await window.codeOf(memory.search("mug")));
        out.push(await window.codeOf(memory.search("mug")));
        out.push(await window.codeOf(memory.upsert({ id: 1 })));
        return out;
      }),
    ).toEqual([
      ["engine_stopped", 1],
      "engine_stopped",
      "engine_stopped",
      [1],
      1,
      ...Array(3).fill("engine_stopped"),
    ]);
  });

  test("an index that another tab deletes ends in all of them", async () => {
    const [page, other] = [await kept(), await kept()];
    await page.evaluate(() => window.index.upsert({ id: 1, name: "Mug" }));
    await other.evaluate(() => window.T.deleteIndex("kept"));
    const ended = () =>
      page.evaluate(async () => [
        await window.codeOf(window.index.search("mug")),
        await window.codeOf(window.index.upsert({ id: 2, name: "Mug" })),
        await window.codeOf(window.index.persist()),
      ]);
    expect(await ended()).toEqual(Array(3).fill("index_deleted"));
    const next = await kept();
    expect(await documents(next)).toBe(0);
    expect(await ended()).toEqual(Array(3).fill("index_deleted"));
    // Nothing there is no error.
    await next.evaluate(() => window.T.deleteIndex("never"));
  });

  test.skipIf(name !== "chromium")("the user clears the site's data", async () => {
    const page = await kept();
    await page.evaluate(() => window.index.upsert({ id: 1, name: "Mug" }));
    const devtools = await page.context().newCDPSession(page);
    await devtools.send("Storage.clearDataForOrigin", { origin: site.url, storageTypes: "all" });
    expect(
      await page.evaluate(() => window.codeOf(window.index.upsert({ id: 2, name: "Mug" }))),
    ).toBe("index_deleted");
    expect(await documents(await kept())).toBe(0);
  });

  test("other settings index the kept documents again, when they fit", async () => {
    const page = await kept();
    await page.evaluate(() => window.index.upsert({ id: 1, name: "Mugs", brand: "Acme" }));
    const searched = (page: Page) =>
      page.evaluate(async () => [
        (await window.index.search("mug")).total_hits,
        (await window.index.search("acme")).total_hits,
      ]);
    expect(await searched(page)).toEqual([1, 1]);
    const fits = { language: "none", fields: { name: "title", brand: "filter" } } as const;
    const next = await kept(undefined, fits);
    expect(await searched(next)).toEqual([0, 0]);
    // The older page still finds what it had, and cannot write what the new settings may not have.
    expect(await page.evaluate(() => window.codeOf(window.index.upsert({ id: 2, sku: "A" })))).toBe(
      "schema_changed",
    );
    expect(await searched(page)).toEqual([1, 1]);
    const refused = await next.evaluate(() =>
      window.T.openOrCreate("kept", { schema: { fields: { name: "title" } } }).then(
        () => "opened",
        (e: unknown) => `${(e as Failure).code}: ${(e as Failure).message}`,
      ),
    );
    expect(refused).toStartWith("schema_changed: the kept documents of `kept` do not fit");
    expect(refused).toContain("`brand`");
    expect(await documents(await kept(undefined, null))).toBe(1);
  });

  test("replaced documents give their room back", async () => {
    const [page, other] = [await kept(), await kept()];
    const replace = (rounds: number) =>
      page.evaluate(async (rounds) => {
        for (let round = 0; round < rounds; round++) {
          const docs = Array.from({ length: 1500 }, (_, i) => ({
            id: i,
            name: `Mug ${round}`,
            text: "Light and hard to break ".repeat(10),
          }));
          await window.index.upsert(docs);
        }
        return (await window.index.stats()).memory_bytes;
      }, rounds);
    await replace(1);
    const [, bytes] = await stored(page);
    const some = await replace(8);
    const [, after] = await stored(page);
    expect(after).toBeLessThan(3.1 * bytes);
    const more = await replace(8);
    expect(more).toBeLessThan(1.5 * some);
    for (const reader of [page, other, await kept()]) {
      await reader.evaluate(() => window.index.upsert({ id: 5000, name: "Tent" }));
      expect(
        await reader.evaluate(async () => [
          (await window.index.search("mug", { need_exact_total: true })).total_hits,
          (await window.index.search("7")).total_hits > 0,
          (await window.index.search("6")).total_hits,
          (await window.index.stats()).documents,
        ]),
      ).toEqual([1500, true, 0, 1501]);
    }
  });

  test("many small writes are packed together", async () => {
    const page = await kept();
    await page.evaluate(async () => {
      const calls = Array.from({ length: 1300 }, (_, id) => window.index.upsert({ id, name: "M" }));
      await Promise.all(calls);
      await window.index.upsert({ id: 1300, name: "M" });
    });
    const [entries] = await stored(page);
    expect(entries).toBeLessThan(1000);
    expect(await documents(await kept())).toBe(1301);
  });

  test("rewrite keeps all documents after rejected update, rejected sync, or aborted rewrite", async () => {
    const page = await kept("faulty");
    const pad = "x".repeat(1200);
    await page.evaluate(async (pad) => {
      const batch = Array.from({ length: 1100 }, (_, i) => ({
        id: i + 1,
        name: `Doc ${i + 1}`,
        text: pad,
      }));
      await window.index.upsert(batch);
      // Rejected update and rejected sync must not leave stale NOTED state behind.
      await window.codeOf(window.index.update(1, { unknown_field: 1 }));
      await window.codeOf(window.index.sync([]));
      // Trigger #tidy()/#rewrite() via small writes (> 1000 entries).
      const small = Array.from({ length: 1100 }, (_, i) =>
        window.index.upsert({ id: 2000 + i, name: "Extra" }),
      );
      await Promise.all(small);
      await window.index.upsert({ id: 4000, name: "Done" });
    }, pad);
    expect(await documents(await kept())).toBe(2201);

    // Abort a multi-chunk #rewrite() on chunk 2, then rewrite again cleanly.
    const page2 = await kept("faulty");
    await page2.evaluate(async () => {
      await window.fault("rewrite_chunk2");
      const first = Array.from({ length: 1200 }, (_, i) =>
        window.index.upsert({ id: 5000 + i, name: "More" }),
      );
      await Promise.all(first);
      await window.fault("");
      const second = Array.from({ length: 2600 }, (_, i) =>
        window.index.upsert({ id: 7000 + i, name: "Again" }),
      );
      await Promise.all(second);
      await window.index.upsert({ id: 10000, name: "Final" });
    });
    expect(await documents(await kept())).toBe(6002);
  });

  test("queued writes after a faulting read keep existing documents and end memory indexes", async () => {
    const page = await kept("faulty");
    const result = await page.evaluate(async () => {
      await window.index.upsert([
        { id: 1, name: "Enamel mug" },
        { id: 2, name: "Steel cup" },
      ]);
      // Queue an upsert + update + sync while a concurrent read trips EngineStopped.
      await window.fault("search_ids");
      const w1 = window.index.upsert({ id: 3, name: "Camp pot" });
      const readErr = window.codeOf(window.index.searchIds("mug"));
      const upd = window.index.update(1, { name: "Blue mug" });
      const synced = window.index.sync([{ id: 1, name: "Blue mug" }]);
      const [, err, updateReport, syncReport] = await Promise.all([w1, readErr, upd, synced]);
      return {
        err,
        updated: updateReport.count,
        missing: updateReport.missing,
        deleted: syncReport.deleted,
        found: (await window.index.search("blue")).hits.map((h) => h.id),
      };
    });
    expect(result).toEqual({
      err: "engine_stopped",
      updated: 1,
      missing: [],
      deleted: 2,
      found: [1],
    });
    expect(await documents(await kept())).toBe(1);

    // Synchronous-post delete overlapping a faulting read must not resurrect the stopped engine.
    const overlap = await page.evaluate(async () => {
      await window.fault("search_ids");
      const [deleted, readCode] = await Promise.all([
        window.index.delete(999),
        window.codeOf(window.index.searchIds("blue")),
      ]);
      const hits = (await window.index.search("blue")).hits.map((h) => h.id);
      return { deleted, readCode, hits };
    });
    expect(overlap).toEqual({ deleted: 1, readCode: "engine_stopped", hits: [1] });

    // In-memory index: faulting read ends the index cleanly so queued writes fail with engine_stopped.
    const mem = await page.evaluate(async () => {
      window.index.close();
      const m = await window.T.createEmpty();
      await m.upsert({ id: 1, title: "Mug" });
      await window.fault("search_ids");
      const [readCode, writeCode] = await Promise.all([
        window.codeOf(m.searchIds("mug")),
        window.codeOf(m.upsert({ id: 2, title: "Cup" })),
      ]);
      m.close();
      return [readCode, writeCode];
    });
    expect(mem).toEqual(["engine_stopped", "engine_stopped"]);
  });

  test("says what is wrong when its files are not there", async () => {
    const opened = (page: Page) =>
      page.evaluate(() =>
        window.T.createEmpty().then(
          () => "opened",
          (e: unknown) => `${(e as Failure).code}: ${(e as Failure).message}`,
        ),
      );
    expect(await opened(await tab("worker404"))).toContain("engine_stopped: the search worker");
    expect(await opened(await tab("wasm404"))).toMatch(/^engine_stopped: .*wasm answered with 404/);
    expect(await opened(await tab("fullonly"))).toBe("opened");
    expect(await opened(await tab("untyped"))).toBe("opened");
    const badWorker = await (
      await tab()
    ).evaluate(() =>
      window.T.createEmpty({ workerUrl: "https://[" }).then(
        () => "opened",
        (e: unknown) => `${(e as Failure).code}: ${(e as Failure).message}`,
      ),
    );
    expect(badWorker).toContain("engine_stopped: the search worker did not start:");
    errors.length = 0;
  });

  test("loads the full engine for non-English languages and on reopen without schema", async () => {
    const page = await tab();
    const hits = await page.evaluate(async () => {
      const first = await window.T.openOrCreate("german_docs", {
        schema: { language: "german" },
      });
      await first.upsert({ id: 1, title: "Häuser und Gärten", body: "Größere Städte" });
      const firstHits = (await first.search("haus")).hits.map((h) => h.id);
      first.close();

      // Reopening without passing schema reads the stored German schema and upgrades to the full WASM.
      const second = await window.T.openOrCreate("german_docs");
      const secondHits = (await second.search("stadt")).hits.map((h) => h.id);
      second.close();
      await window.T.deleteIndex("german_docs");
      return { firstHits, secondHits };
    });
    expect(hits).toEqual({ firstHits: [1], secondHits: [1] });
  });

  test("preserves require_customer_filter when reopening a kept browser index", async () => {
    const page = await tab();
    const out = await page.evaluate(async () => {
      const said = (call: Promise<unknown>) => call.then(() => "ok", String);
      const fields = { title: "title", shop: "customer" } as const;
      const first = await window.T.openOrCreate("strict_kept", {
        schema: { fields, require_customer_filter: true },
      });
      await first.upsert([
        { id: 1, title: "enamel mug", shop: 7 },
        { id: 2, title: "ceramic mug", shop: 8 },
      ]);
      first.close();

      // Reopen with just the original fields (omitting require_customer_filter): must stay strict.
      const withFields = await window.T.openOrCreate("strict_kept", {
        schema: { fields },
      });
      const fieldsUnscoped = await said(withFields.search("mug"));
      const fieldsScoped = (await withFields.search("mug", { filter: { shop: 7 } })).hits.map(
        (h) => h.id,
      );
      withFields.close();

      // Explicit downgrade attempt must be rejected before persisting.
      const downgradeErr = await window.T.openOrCreate("strict_kept", {
        schema: { fields, require_customer_filter: false },
      }).then(
        () => "ok",
        (e: unknown) => {
          const err = e as Error & { code?: string };
          return `${err.code}: ${err.message}`;
        },
      );

      // Reopen without a schema: stored schema must still enforce require_customer_filter.
      const withoutSchema = await window.T.openOrCreate("strict_kept");
      const noSchemaUnscoped = await said(withoutSchema.search("mug"));
      const noSchemaScoped = (await withoutSchema.search("mug", { filter: { shop: 8 } })).hits.map(
        (h) => h.id,
      );
      withoutSchema.close();
      await window.T.deleteIndex("strict_kept");
      return {
        fieldsUnscoped,
        fieldsScoped,
        downgradeErr,
        noSchemaUnscoped,
        noSchemaScoped,
      };
    });
    expect(out.fieldsUnscoped).toContain("require_customer_filter");
    expect(out.fieldsScoped).toEqual([1]);
    expect(out.downgradeErr).toContain("schema_changed");
    expect(out.noSchemaUnscoped).toContain("require_customer_filter");
    expect(out.noSchemaScoped).toEqual([2]);
  });

  test("refuses upgrading a permissive kept browser index to require_customer_filter in place until deleted and recreated", async () => {
    const page = await tab();
    const out = await page.evaluate(async () => {
      const fields = { title: "title", shop: "customer" } as const;
      const permissive = await window.T.openOrCreate("perm_to_strict", {
        schema: { fields },
      });
      await permissive.upsert([
        { id: 1, title: "enamel mug", shop: 7 },
        { id: 2, title: "ceramic mug", shop: 8 },
      ]);

      // Attempting to enable require_customer_filter in place must fail with schema_changed.
      const upgradeErr = await window.T.openOrCreate("perm_to_strict", {
        schema: { fields, require_customer_filter: true },
      }).then(
        () => "ok",
        (e: unknown) => {
          const err = e as Error & { code?: string };
          return `${err.code}: ${err.message}`;
        },
      );
      permissive.close();

      // Deleting and recreating with require_customer_filter: true succeeds and enforces filtering.
      await window.T.deleteIndex("perm_to_strict");
      const strict = await window.T.openOrCreate("perm_to_strict", {
        schema: { fields, require_customer_filter: true },
      });
      await strict.upsert([
        { id: 1, title: "enamel mug", shop: 7 },
        { id: 2, title: "ceramic mug", shop: 8 },
      ]);
      const unscoped = await strict.search("mug").then(() => "ok", String);
      const scoped = (await strict.search("mug", { filter: { shop: 7 } })).hits.map((h) => h.id);
      strict.close();
      await window.T.deleteIndex("perm_to_strict");
      return { upgradeErr, unscoped, scoped };
    });
    expect(out.upgradeErr).toContain("schema_changed");
    expect(out.upgradeErr).toContain("delete and recreate");
    expect(out.unscoped).toContain("require_customer_filter");
    expect(out.scoped).toEqual([1]);
  });

  test("stores strict require_customer_filter kept indexes at IndexedDB version 2 to block older v1 workers", async () => {
    const page = await tab();
    const out = await page.evaluate(async () => {
      const fields = { title: "title", shop: "customer" } as const;
      const openVersion = (dbName: string, version?: number) =>
        new Promise<{ ok: true; version: number } | { ok: false; name: string }>((resolve) => {
          const req =
            version === undefined ? indexedDB.open(dbName) : indexedDB.open(dbName, version);
          req.onsuccess = () => {
            const db = req.result;
            const v = db.version;
            db.close();
            resolve({ ok: true, version: v });
          };
          req.onerror = () => {
            resolve({ ok: false, name: req.error?.name ?? "Error" });
          };
        });

      const strict = await window.T.openOrCreate("strict_v2", {
        schema: { fields, require_customer_filter: true },
      });
      await strict.upsert([
        { id: 1, title: "enamel mug", shop: 7 },
        { id: 2, title: "ceramic mug", shop: 8 },
      ]);
      strict.close();

      // 1. Strict kept index is stored at IndexedDB version 2.
      const strictActual = await openVersion("talonsearch:strict_v2");
      // 2. Older v1 worker calling indexedDB.open(dbName, 1) fails with VersionError without modifying anything.
      const olderWorker = await openVersion("talonsearch:strict_v2", 1);

      // 3. Reopening with the current worker still rejects an unscoped search and allows a scoped search.
      const reopened = await window.T.openOrCreate("strict_v2");
      const unscoped = await reopened.search("mug").then(() => "ok", String);
      const scoped = (await reopened.search("mug", { filter: { shop: 7 } })).hits.map((h) => h.id);
      reopened.close();
      await window.T.deleteIndex("strict_v2");

      // 4. Existing permissive kept index remains at IndexedDB version 1 and opens normally.
      const permissive = await window.T.openOrCreate("perm_v1", { schema: { fields } });
      await permissive.upsert({ id: 1, title: "enamel mug", shop: 7 });
      permissive.close();
      const permActual = await openVersion("talonsearch:perm_v1");
      const permReopened = await window.T.openOrCreate("perm_v1");
      const permHits = (await permReopened.search("mug")).hits.map((h) => h.id);
      permReopened.close();
      await window.T.deleteIndex("perm_v1");

      return { strictActual, olderWorker, unscoped, scoped, permActual, permHits };
    });
    expect(out.strictActual).toEqual({ ok: true, version: 2 });
    expect(out.olderWorker).toEqual({ ok: false, name: "VersionError" });
    expect(out.unscoped).toContain("require_customer_filter");
    expect(out.scoped).toEqual([1]);
    expect(out.permActual).toEqual({ ok: true, version: 1 });
    expect(out.permHits).toEqual([1]);
  });

  test("complete checks past high-frequency non-completing stems in WASM", async () => {
    const page = await tab();
    const completions = await page.evaluate(async () => {
      const index = await window.T.createEmpty();
      const docs = [
        ...Array.from({ length: 5 }, (_, i) => ({ id: i + 1, title: "can" })),
        ...Array.from({ length: 4 }, (_, i) => ({ id: i + 10, title: "cane" })),
        ...Array.from({ length: 3 }, (_, i) => ({ id: i + 20, title: "ca" })),
        ...Array.from({ length: 2 }, (_, i) => ({ id: i + 30, title: "cae" })),
        { id: 40, title: "cancel" },
      ];
      await index.upsert(docs);
      const out = await index.complete("canc", { limit: 1 });
      index.close();
      return out;
    });
    expect(completions).toEqual(["cancel"]);
  });

  test("searches inside Japanese text when a page asks for it, and in a bundle that has some", async () => {
    const page = await tab();
    const engines: string[] = [];
    page.on("request", (request) => {
      if (request.url().endsWith(".wasm")) {
        engines.push(request.url().split("/").at(-1) ?? "");
      }
    });
    const doc = { id: 1, title: "東京タワー" };
    const counts = await page.evaluate(async (doc) => {
      const found: number[] = [];
      const count = async (index: Awaited<ReturnType<typeof window.T.createEmpty>>) => {
        found.push((await index.search("東京")).total_hits);
        index.close();
      };
      for (const opts of [{}, { cjk: true }, { cjk: true, worker: false }]) {
        const index = await window.T.createEmpty(opts);
        await index.upsert(doc);
        await count(index);
      }
      // What is kept depends on neither, so a page can change its mind.
      for (const cjk of [false, true]) {
        const index = await window.T.openOrCreate("japanese", { cjk });
        if (!cjk) {
          await index.upsert(doc);
        }
        await count(index);
      }
      await window.T.deleteIndex("japanese");
      await count(await window.T.openBundle("/japanese.tsb"));
      // A bundle without such text can still be asked for it.
      for (const opts of [{}, { cjk: true }]) {
        const index = await window.T.openBundle("/products.tsb", opts);
        found.push(Math.min((await index.search("stove検索")).total_hits, 1));
        found.push((await index.search("stove検索", { default_operator: "and" })).total_hits);
        index.close();
      }
      return found;
    }, doc);
    expect(counts).toEqual([0, 1, 1, 0, 1, 1, 0, 0, 1, 0]);
    // Firefox and WebKit do not report what a worker loads.
    if (name === "chromium" && engines.length > 1) {
      expect(new Set(engines)).toEqual(
        new Set([
          "talonsearch-en.wasm",
          "talonsearch.wasm",
          "talonsearch-bundle-en.wasm",
          "talonsearch-bundle.wasm",
        ]),
      );
    }
  });

  test("opens pre-built read-only bundles from URL, Uint8Array, and ArrayBuffer", async () => {
    const page = await tab();
    const result = await page.evaluate(async () => {
      const idx = await window.T.openBundle("/products.tsb");
      const stats = await idx.stats();
      const mug = await idx.search("steel cup", {
        typed_words_first: false,
        limit: 5,
        highlight: true,
        include_docs: true,
      });
      const sorted = await idx.search("*", {
        filter: { shop: 1, price: { min: 3, max: 20 } },
        sort: ["-price", "id"],
        limit: 5,
      });
      const faceted = await idx.search("hard", {
        facets: ["brand", { field: "made", every: "quarter" }],
        need_exact_total: true,
      });
      const typo = await idx.search("blankte", { allow_typos: true, limit: 5 });
      const infix = await idx.search("*mel*", { limit: 5 });
      const prefix = await idx.search("camping stov", {
        prefix_last_term: true,
        default_operator: "and",
        limit: 5,
      });
      const ids = await idx.searchIds("stove", { filter: { shop: [0, 2] } });
      const completed = await idx.complete("hot en", { filter: { shop: 1 } });
      const doc1 = await idx.getDoc(1);
      const writeCodes = [
        await window.codeOf(idx.upsert({ id: 999, name: "Nope" })),
        await window.codeOf(idx.update(1, { name: "Nope" })),
        await window.codeOf(idx.delete(1)),
        await window.codeOf(idx.sync([{ id: 1, name: "Nope" }])),
        await window.codeOf(idx.persist()),
      ];
      const isReadOnly = idx.isReadOnly;
      idx.close();

      // Loading from caller-owned ArrayBuffer and Uint8Array must not detach caller's buffer.
      const buf = await (await fetch("/text-ids.tsb")).arrayBuffer();
      const view = new Uint8Array(buf);
      const textIdx = await window.T.openBundle(view);
      const textDoc = await textIdx.getDoc("guides/ümlaut");
      const textIds = (await textIdx.searchIds("offline")).ids;
      const viewStillIntact = view.byteLength === buf.byteLength && buf.byteLength > 0;
      textIdx.close();

      // Another language than English loads talonsearch-bundle.wasm.
      const de = await window.T.openBundle("/german.tsb");
      const deHits = (await de.search("haus")).hits.map((h) => h.id);
      de.close();

      // Corrupted and 404 bundles fail cleanly with invalid_bundle.
      const corruptCode = await window.codeOf(window.T.openBundle("/corrupt.tsb"));
      const missingCode = await window.codeOf(window.T.openBundle("/does-not-exist.tsb"));

      // Rejected fetch, interrupted body read, and AbortSignal cancellation.
      const realFetch = window.fetch;
      let fetchRejectCode: unknown;
      let bodyRejectCode: unknown;
      let abortFetchName: string | undefined;
      let abortBodyName: string | undefined;
      const setFetch = (fn: () => Promise<Response>) => {
        Object.assign(window, { fetch: fn });
      };
      try {
        setFetch(() => Promise.reject(new TypeError("network down")));
        fetchRejectCode = await window.codeOf(window.T.openBundle("/net-fail.tsb"));

        setFetch(() =>
          Promise.resolve({
            ok: true,
            status: 200,
            arrayBuffer: () => Promise.reject(new Error("stream interrupted")),
          } as unknown as Response),
        );
        bodyRejectCode = await window.codeOf(window.T.openBundle("/body-fail.tsb"));

        window.fetch = realFetch;
        const preAborted = new AbortController();
        preAborted.abort();
        abortFetchName = await window.T.openBundle("/products.tsb", {
          signal: preAborted.signal,
        }).then(
          () => "opened",
          (e: unknown) =>
            `${(e as Error).name}:${(e as { code?: unknown }).code === "invalid_bundle" ? "wrapped" : "preserved"}`,
        );

        const bodyAborted = new AbortController();
        setFetch(() =>
          Promise.resolve({
            ok: true,
            status: 200,
            arrayBuffer: () => {
              bodyAborted.abort();
              return Promise.reject(new DOMException("aborted", "AbortError"));
            },
          } as unknown as Response),
        );
        abortBodyName = await window.T.openBundle("/products.tsb", {
          signal: bodyAborted.signal,
        }).then(
          () => "opened",
          (e: unknown) =>
            `${(e as Error).name}:${(e as { code?: unknown }).code === "invalid_bundle" ? "wrapped" : "preserved"}`,
        );
      } finally {
        window.fetch = realFetch;
      }

      return {
        isReadOnly,
        documents: stats.documents,
        mugTotal: mug.total_hits,
        mugFirstTitle: mug.hits[0]?.highlighted_title,
        sortedIds: sorted.hits.map((h) => h.id),
        brandFacets: faceted.facets?.["brand"],
        typoTotal: typo.total_hits,
        infixTotal: infix.total_hits,
        prefixTotal: prefix.total_hits,
        stoveIds: [...ids.ids].slice(0, 5),
        completed,
        doc1Name: (doc1 as { name?: string } | null)?.name,
        writeCodes,
        textDoc,
        textIds,
        viewStillIntact,
        deHits,
        corruptCode,
        missingCode,
        fetchRejectCode,
        bodyRejectCode,
        abortFetchName,
        abortBodyName,
      };
    });

    const nativeIdx = native(PRODUCTS);
    nativeIdx.upsert(BUNDLE_DOCS);
    nativeIdx.compact(1);
    const nativeSorted = nativeIdx.search("*", {
      filter: { shop: 1, price: { min: 3, max: 20 } },
      sort: ["-price", "id"],
      limit: 5,
    });
    const nativeStoveIds = [...nativeIdx.searchIds("stove", { filter: { shop: [0, 2] } }).ids];
    const nativeCompleted = nativeIdx.complete("hot en", { filter: { shop: 1 } });
    nativeIdx.close();

    expect(result.isReadOnly).toBe(true);
    expect(result.documents).toBe(120);
    expect(result.mugTotal).toBeGreaterThan(0);
    expect(result.mugFirstTitle).toContain("<mark>");
    expect(result.sortedIds).toEqual(nativeSorted.hits.map((h) => h.id));
    expect(result.brandFacets).toBeDefined();
    expect(result.typoTotal).toBe(30);
    expect(result.infixTotal).toBe(30);
    expect(result.prefixTotal).toBe(30);
    expect(result.stoveIds).toEqual(nativeStoveIds.slice(0, 5));
    expect(result.completed).toEqual(nativeCompleted);
    expect(result.doc1Name).toBe("Enamel mug 0");
    expect(result.writeCodes).toEqual([
      "read_only",
      "read_only",
      "read_only",
      "read_only",
      "read_only",
    ]);
    expect(result.textDoc).toEqual({
      slug: "guides/ümlaut",
      name: "Browser Bundle",
      body: "Fast static docs search",
    });
    expect(result.textIds).toEqual(["guides/start"]);
    expect(result.viewStillIntact).toBe(true);
    expect(result.deHits).toEqual([1]);
    expect(result.corruptCode).toBe("invalid_bundle");
    expect(result.missingCode).toBe("invalid_bundle");
    expect(result.fetchRejectCode).toBe("invalid_bundle");
    expect(result.bodyRejectCode).toBe("invalid_bundle");
    expect(result.abortFetchName).toBe("AbortError:preserved");
    expect(result.abortBodyName).toBe("AbortError:preserved");
  });

  test("a wrong call", async () => {
    const page = await tab();
    expect(
      await page.evaluate(async () => {
        const said = (call: Promise<unknown>) => call.then(String, String);
        const index = await window.T.createEmpty();
        const out = [
          await said(window.T.openOrCreate("")),
          await said(window.T.openOrCreate("x", { fields: {} } as object)),
          await said(window.T.openOrCreate("x", { schema: { fields: { a: "titel" as "title" } } })),
          await said(index.persist()),
        ];
        const pending = said(index.search("mug"));
        index.close();
        out.push(await pending, await said(index.search("mug")));
        const names = await indexedDB.databases();
        return [...out, names.length];
      }),
    ).toEqual([
      "TypeError: openOrCreate(name, { schema }) needs a name to keep the documents under",
      "TypeError: openOrCreate: unknown option `fields`; write it as { schema: { fields: ... } }",
      expect.stringContaining("did you mean `title`?"),
      "Error: this index is only in memory; `openOrCreate` keeps one",
      "Error: this TalonBrowserIndex is closed",
      "Error: this TalonBrowserIndex is closed",
      0,
    ]);
  });

  test("loads custom workerUrl, wasmUrl, wasmModule, and worker: false main-thread mode", async () => {
    // Load browser.js from `/worker404/` so default worker URL would 404 if accidentally used.
    const page = await tab("worker404");
    const result = await page.evaluate(async () => {
      const hashed = await window.T.openOrCreate("hashed_kept", {
        schema: { fields: { name: "title", price: "number" } },
        workerUrl: "/hashed/worker-abc123.js",
        wasmUrl: "/hashed/engine-d4e5f6.wasm",
      });
      await hashed.upsert([
        { id: 1, name: "Enamel mug", price: 12 },
        { id: 2, name: "Camp stove", price: 45 },
      ]);
      const hashedIds = (await hashed.search("mug")).hits.map((h) => h.id);
      hashed.close();

      // Pre-compiled WebAssembly.Module works in both worker and main-thread modes.
      const compiled = await WebAssembly.compileStreaming(fetch("/hashed/engine-d4e5f6.wasm"));
      const withModule = await window.T.createEmpty({
        workerUrl: new URL("/hashed/worker-abc123.js", location.href),
        wasmModule: compiled,
      });
      await withModule.upsert({ id: 10, title: "Steel mug" });
      const moduleHits = (await withModule.search("steel")).hits.map((h) => h.id);
      withModule.close();

      const mainThread = await window.T.createEmpty({
        schema: { fields: { name: "title", tag: "filter" } },
        wasmUrl: new URL("/hashed/engine-d4e5f6.wasm", location.href),
        worker: false,
      });
      await mainThread.upsert([
        { id: 1, name: "Blue mug", tag: "cups" },
        { id: 2, name: "Red tent", tag: "camp" },
      ]);
      await mainThread.update(1, { name: "Cobalt mug" });
      const mainHits = (await mainThread.search("cobalt", { filter: { tag: "cups" } })).hits.map(
        (h) => h.id,
      );
      const mainIds = [...(await mainThread.searchIds("tent")).ids];
      const mainCompletions = await mainThread.complete("coba");
      const mainStats = (await mainThread.stats()).documents;
      const persistErr = await mainThread.persist().then(String, String);
      mainThread.close();

      const mainModule = await window.T.createEmpty({ wasmModule: compiled, worker: false });
      await mainModule.upsert({ id: 7, title: "Lantern" });
      const mainModuleHits = (await mainModule.search("lantern")).hits.map((h) => h.id);
      mainModule.close();

      const refused = await window.T.openOrCreate("nope", { worker: false }).then(String, String);
      await window.T.deleteIndex("hashed_kept");
      return {
        hashedIds,
        moduleHits,
        mainHits,
        mainIds,
        mainCompletions,
        mainStats,
        persistErr,
        mainModuleHits,
        refused,
      };
    });
    expect(result).toEqual({
      hashedIds: [1],
      moduleHits: [10],
      mainHits: [1],
      mainIds: [2],
      mainCompletions: ["cobalt"],
      mainStats: 2,
      persistErr: "Error: this index is only in memory; `openOrCreate` keeps one",
      mainModuleHits: [7],
      refused: expect.stringContaining("openOrCreate: `worker: false` is not supported"),
    });
  });

  test("honors AbortSignal before send and in flight without stopping the worker", async () => {
    const page = await tab();
    const result = await page.evaluate(async () => {
      const index = await window.T.createEmpty();
      await index.upsert([
        { id: 1, title: "Enamel mug", body: "Warm coffee" },
        { id: 2, title: "Steel mug", body: "Cold water" },
      ]);

      const reasonOf = (p: Promise<unknown>): Promise<string> =>
        p.then(
          () => "resolved",
          (e: unknown) => (e instanceof Error ? `${e.name}:${e.message}` : String(e)),
        );

      // Already-aborted signals reject immediately with signal.reason across all 5 query methods.
      const pre = new AbortController();
      pre.abort(new DOMException("stop now", "AbortError"));
      const preResults = [
        await reasonOf(index.search("mug", { signal: pre.signal })),
        await reasonOf(
          index.searchStructured({ query: { kind: "match_all" }, signal: pre.signal }),
        ),
        await reasonOf(index.msearch([{ q: "mug" }], { signal: pre.signal })),
        await reasonOf(index.searchIds("mug", { signal: pre.signal })),
        await reasonOf(index.complete("en", { signal: pre.signal })),
      ];

      // In-flight abort rejects caller immediately without terminating the worker.
      const inFlight = new AbortController();
      const pending = index.search("mug", { signal: inFlight.signal });
      inFlight.abort("user-cancelled");
      const inFlightReason = await reasonOf(pending);

      // Subsequent queries on the same worker still work normally.
      const after = (await index.search("mug")).hits.map((h) => h.id);
      const afterMsearch = (
        await index.msearch([{ q: "enamel" }, { q: "steel" }], {
          signal: new AbortController().signal,
        })
      ).results.map((r) => r.total_hits);
      index.close();
      return { preResults, inFlightReason, after, afterMsearch };
    });
    expect(result).toEqual({
      preResults: Array(5).fill("AbortError:stop now"),
      inFlightReason: "user-cancelled",
      after: [1, 2],
      afterMsearch: [1, 1],
    });
  });
});
