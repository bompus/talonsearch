// A search with up to 256 hits comes without JSON, and one with more has it. Both must take a filter for the same.
// Bun and Node.js reach the library in two ways, so each runs this.
import assert from "node:assert/strict";
import path from "node:path";

const fields = /** @type {const} */ ({
  title: "title",
  shop: "customer",
  status: "filter",
  year: "number",
});

const as = (/** @type {unknown} */ value) => ({ toJSON: () => value });
/** What a `toJSON` gives for the field `shop`, and what it gives for any other name. */
const asShop = (/** @type {unknown} */ value, /** @type {unknown} */ other) => ({
  toJSON: (/** @type {string} */ key) => (key === "shop" ? value : other),
});

/** @type {(() => unknown)[]} */
const filters = [
  () => undefined,
  () => null,
  () => ({}),
  // JSON leaves these out, and the search would find the documents of everyone.
  () => ({ shop: undefined }),
  () => ({ shop: as(undefined) }),
  () => ({ shop: as(() => 7) }),
  () => ({ status: as(undefined) }),
  () => ({ shop: 7, status: as(undefined) }),
  () => ({ shop: () => 7 }),
  () => ({ shop: Object.assign(() => 7, as(7)) }),
  () => ({ shop: Symbol("7") }),
  () => ({ shop: as(undefined), status: as(undefined) }),
  () => as({ shop: 7 }),
  () => ({ shop: 7, ...as({}) }),
  () => ({ shop: { not: as(undefined) } }),
  () => ({ shop: [as(undefined)] }),
  () => ({ status: [undefined] }),
  () => ({ status: { not: undefined } }),
  () => ({ year: { min: as(undefined) } }),
  () => ({ year: { min: 2020, max: as(undefined) } }),
  () => ({ year: { min: undefined } }),
  () => ({ shop: null }),
  () => ({ shop: as(null) }),
  () => ({ shop: Number.NaN }),
  () => ({ shop: new Date(Number.NaN) }),
  () => ({ shop: 7n }),
  () => ({ shop: asShop(undefined, 7) }),
  // These have a value.
  () => ({ shop: asShop(7, 8) }),
  () => ({ shop: asShop(7, undefined) }),
  () => ({ shop: asShop(7, undefined), status: "active" }),
  () => ({ shop: as(7) }),
  () => ({ shop: Object(7) }),
  () => ({ shop: "7", status: as("active") }),
  () => ({ shop: [7, as(8)] }),
  () => ({ year: { min: as(2024) } }),
  () => ({ status: 'a "b" \\ \u0000 \ud800' }),
  () => ({ 'no "such" field': 1 }),
  () => JSON.parse('{"__proto__": 7}'),
  () => Object.create({ shop: 7 }),
  () => new Map([["shop", 7]]),
];

/**
 * @param {{ openOrCreate: (dir: string, opts: any) => any, searchIndexes: (named: any, q: string, opts: any) => any }} Native
 * @param {string} dir
 * @param {object} opts
 */
export function checkFilterWays(Native, dir, opts) {
  const make = (/** @type {string} */ name) => {
    const index = Native.openOrCreate(path.join(dir, name), { ...opts, schema: { fields } });
    index.upsert([
      { id: 1, title: "alpha", shop: 7, status: "active", year: 2024 },
      { id: 2, title: "alpha", shop: 8, status: "sold", year: 2020 },
    ]);
    return index;
  };
  const outcome = (/** @type {() => any} */ search) => {
    try {
      const { hits, total_hits } = search();
      return { ids: hits.map((/** @type {{ id: number }} */ hit) => hit.id), total_hits };
    } catch (error) {
      const { name, message, code } = /** @type {Error & { code?: string }} */ (error);
      // The command around the filter moves the place.
      return { name, message: message.replace(/ at line 1 column \d+$/, ""), code };
    }
  };
  const index = make("filter-ways");
  let refused = 0;
  for (const filter of filters) {
    const [short, long] = [256, 257].map((limit) =>
      outcome(() => index.search("alpha", { filter: filter(), limit })),
    );
    assert.deepEqual(short, long, `${filter}`);
    refused += short && "message" in short ? 1 : 0;
  }
  assert.ok(refused > 15 && refused < filters.length - 8, `${refused} are refused`);
  for (const lost of [as(undefined), undefined]) {
    for (const limit of [1, 256, 257]) {
      const search = () => index.search("alpha", { filter: { shop: lost }, limit });
      assert.throws(search, /`shop` has no value/);
    }
  }
  if ("rawJSON" in JSON) {
    const shop = /** @type {any} */ (JSON).rawJSON("1704067199.999999999");
    for (const filter of [{ shop }, { shop, status: undefined }]) {
      for (const limit of [256, 257]) {
        assert.throws(() => index.search("alpha", { filter, limit }), /shop/);
      }
      assert.throws(() => index.complete("al", { filter }), /shop/);
      assert.throws(() => index.searchIds("alpha", { filter }), /shop/);
      assert.throws(() => Native.searchIndexes({ index }, "alpha", { filter }), /shop/);
    }
  }
  for (const other of [8, undefined]) {
    for (const limit of [256, 257]) {
      const { hits } = index.search("alpha", { filter: { shop: asShop(7, other) }, limit });
      assert.deepEqual(
        hits.map((/** @type {{ id: number }} */ hit) => hit.id),
        [1],
      );
    }
  }
  for (const limit of [256, 257]) {
    let times = 0;
    const shop = { toJSON: () => (times++ === 0 ? undefined : 8) };
    assert.throws(() => index.search("alpha", { filter: { shop }, limit }), /`shop` has no value/);
    assert.equal(times, 1);
    let reads = 0;
    const filter = {
      get shop() {
        return ++reads === 1 ? 7 : 8;
      },
      status: as(undefined),
    };
    assert.equal(index.search("alpha", { filter, limit }).hits[0].id, 1);
    assert.equal(reads, 1);
  }
  // One that gives something else each time is asked once, so what was looked at is what is sent.
  for (const ask of [
    (/** @type {object} */ filter) => index.search("alpha", { filter, limit: 257 }).total_hits,
    (/** @type {object} */ filter) => index.searchIds("alpha", { filter }).ids.length,
    (/** @type {object} */ filter) =>
      Native.searchIndexes({ index }, "alpha", { filter }).total_hits,
  ]) {
    let times = 0;
    const shop = { toJSON: () => (times++ === 0 ? 7 : undefined) };
    assert.equal(ask({ shop }), 1, `${ask}`);
  }
  for (const query of [`"${"alpha ".repeat(257)}"`, "alpha ".repeat(2000), '"', "@nothing alpha"]) {
    const [short, long] = [256, 257].map((limit) => outcome(() => index.search(query, { limit })));
    assert.deepEqual(short, long);
  }
  index.close();

  // The filter is made into JSON before the library gets the index.
  for (const [at, ask] of [
    (/** @type {any} */ index, /** @type {object} */ filter) => index.search("alpha", { filter }),
    (/** @type {any} */ index, /** @type {object} */ filter) =>
      index.search("alpha", { filter, limit: 257 }),
    (/** @type {any} */ index, /** @type {object} */ filter) =>
      index.searchIds("alpha", { filter }),
    (/** @type {any} */ index, /** @type {object} */ filter) => index.complete("alp", { filter }),
    (/** @type {any} */ index, /** @type {object} */ filter) =>
      Native.searchIndexes({ index }, "alpha", { filter }),
  ].entries()) {
    const closing = make(`closing-${at}`);
    const status = {
      toJSON: () => {
        closing.close();
        return "active";
      },
    };
    assert.throws(() => ask(closing, { shop: 7, status }), /closed/, `${ask}`);
  }
}
