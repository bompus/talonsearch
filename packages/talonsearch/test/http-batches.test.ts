import { expect, test } from "bun:test";
import { TalonHttpClient } from "../src/http.ts";

/** A client whose server only notes the documents of each request. */
function recorder() {
  const requests: { id: number; body?: string }[][] = [];
  const sizes: number[] = [];
  const client = new TalonHttpClient({
    fetch: ((_url: string, init: RequestInit) => {
      const docs = JSON.parse(init.body as string);
      sizes.push((init.body as string).length);
      requests.push(docs);
      return Promise.resolve(Response.json({ ok: true, count: docs.length }));
    }) as unknown as typeof fetch,
  });
  return { client, requests, sizes };
}

const many = (n: number) => Array.from({ length: n }, (_, i) => ({ id: i + 1, title: "Mug" }));

test("an array is sent in the same batches as other iterables", async () => {
  const docs = many(45_000);
  const [array, iterable] = [recorder(), recorder()];
  expect(await array.client.upsert("docs", docs)).toBe(45_000);
  expect(await iterable.client.upsert("docs", new Set(docs))).toBe(45_000);
  expect(array.requests.map((r) => r.length)).toEqual([20_000, 20_000, 5_000]);
  expect(array.requests).toEqual(iterable.requests);
  const none = recorder();
  expect(await none.client.upsert("docs", [])).toBe(0);
  expect(none.requests).toEqual([]);
});

test("large documents are spread over requests, wherever they are in the array", async () => {
  const large = (id: number) => ({ id, body: "x".repeat(3_000_000) });
  const small = many(100);
  const inputs: { id: number; body?: string }[][] = [
    [...small, ...[101, 102, 103, 104, 105, 106, 107].map(large)],
    [...[101, 102, 103, 104, 105, 106, 107].map(large), ...small],
    // Longer than a request may be, so it goes alone, as from any iterable.
    [{ id: 1, body: "x".repeat(17_000_000) }, { id: 2 }],
  ];
  for (const docs of inputs) {
    const { client, requests, sizes } = recorder();
    expect(await client.upsert("docs", docs)).toBe(docs.length);
    expect(requests.flat().map((d) => d.id)).toEqual(docs.map((d) => d.id));
    for (const [i, size] of sizes.entries()) {
      expect(size <= 16 * 1024 * 1024 || requests[i]!.length === 1).toBe(true);
    }
  }
});

test("the text of a batch is never much longer than a request may be", async () => {
  const large = (i: number) => ({
    id: i + 2,
    body: "x".repeat(50_000),
    tags: ["y".repeat(50_000)],
  });
  // The first tells nothing about the others. In the second, quotes double the length of the text.
  const quotes = (i: number) => ({ id: i + 2, body: '"'.repeat(100_000) });
  for (const make of [large, quotes]) {
    const docs = [{ id: 1 }, ...Array.from({ length: 400 }, (_, i) => make(i))];
    const { client, requests, sizes } = recorder();
    const stringify = JSON.stringify;
    let longest = 0;
    JSON.stringify = ((v: unknown) => {
      const json = stringify(v);
      longest = Math.max(longest, json.length);
      return json;
    }) as typeof stringify;
    try {
      await client.upsert("docs", docs);
    } finally {
      JSON.stringify = stringify;
    }
    expect(longest).toBeLessThan(2.1 * 16 * 1024 * 1024);
    expect(Math.max(...sizes)).toBeLessThanOrEqual(16 * 1024 * 1024);
    expect(requests.flat().map((d) => d.id)).toEqual(docs.map((d) => d.id));
  }
});

test("a field named `id` that is not the ID can have any value", async () => {
  // This client does not know which field is the ID. The server does, and checks it.
  const docs = [
    { sku: "a", id: { legacy: 7 } },
    { sku: "b", id: 1.5 },
    { sku: "c", id: null },
  ];
  const { client, requests } = recorder();
  await client.upsert("docs", docs);
  await client.upsert("docs", new Set(docs));
  expect(requests as unknown[]).toEqual([docs, docs]);
});

test("a generator may use one object again and again", async () => {
  const { client, requests } = recorder();
  function* rows() {
    const row = { id: 0 };
    for (row.id = 1; row.id <= 3; row.id++) {
      yield row;
    }
  }
  await client.upsert("docs", rows());
  expect(requests.flat().map((d) => d.id)).toEqual([1, 2, 3]);
});

test("the next batch is made while a request runs, and sent only when that one succeeded", async () => {
  const events: string[] = [];
  let closed = false;
  function* rows() {
    try {
      for (let id = 1; id <= 80_000; id++) {
        if (id % 20_000 === 0) {
          events.push(`made ${id}`);
        }
        yield { id };
      }
    } finally {
      closed = true;
    }
  }
  const client = new TalonHttpClient({
    fetch: (async (_url: string, init: RequestInit) => {
      const docs = JSON.parse(init.body as string) as { id: number }[];
      const last = docs.at(-1)!.id;
      events.push(`sent ${last}`);
      await Bun.sleep(100);
      events.push(`answered ${last}`);
      return last === 40_000
        ? Response.json({ ok: false, error: "disk full" }, { status: 500 })
        : Response.json({ ok: true, count: docs.length });
    }) as unknown as typeof fetch,
  });
  await expect(client.upsert("docs", rows())).rejects.toThrow("disk full");
  expect(events).toEqual([
    "made 20000",
    "sent 20000",
    "made 40000",
    "answered 20000",
    "sent 40000",
    "made 60000",
    "answered 40000",
  ]);
  expect(closed).toBe(true);
});

test("a failed request stops a source that is still being read, and closes it first", async () => {
  let made = 0;
  let closed = false;
  async function* rows() {
    try {
      for (;;) {
        made++;
        if (made > 20_000) {
          await Bun.sleep(1);
        }
        yield { id: made };
      }
    } finally {
      await Bun.sleep(10);
      closed = true;
    }
  }
  const client = new TalonHttpClient({
    fetch: (async () => {
      await Bun.sleep(20);
      return Response.json({ ok: false, error: "disk full" }, { status: 500 });
    }) as unknown as typeof fetch,
  });
  await expect(client.upsert("docs", rows())).rejects.toThrow("disk full");
  expect(closed).toBe(true);
  // The second batch was begun, and given up long before it was full.
  expect(made).toBeGreaterThan(20_000);
  expect(made).toBeLessThan(21_000);
});

test("an error of the source is thrown once what came before it is written", async () => {
  const { client, requests } = recorder();
  function* rows() {
    yield* many(20_000);
    throw new Error("connection lost");
  }
  await expect(client.upsert("docs", rows())).rejects.toThrow("connection lost");
  expect(requests.map((r) => r.length)).toEqual([20_000]);
});
