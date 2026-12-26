import { expect, test } from "bun:test";
import { NO_ROOM, writeJson } from "../src/json-bytes.ts";
import { sendDocs } from "../src/native-core.ts";

const text = (doc: object, room = 1 << 16, start = 3) => {
  const buf = Buffer.alloc(room);
  const end = writeJson(doc, buf, start);
  return end === NO_ROOM ? undefined : buf.toString("utf8", start, end);
};

test("a document is written as JSON.stringify writes it", () => {
  class Row {
    id = 1;
  }
  const values: unknown[] = [
    ["", "a", 'quote " and \\', "line\nand \u0001\u007f\u2028", "é", "🙂", "\ud83d", "\ude42x"],
    [0, -0, 1, 9, 10, 99, 100, 2 ** 31 - 1, 2 ** 31, -1, 1.5, 1e21, Number.NaN, Infinity],
    [true, false, null, undefined, () => 1, Symbol("s")],
    [[1, "a", undefined, [2]], { b: { c: "d" }, e: undefined }, new Date(0), new Map([[1, 2]])],
    [{ toJSON: (key: string) => `field ${key}` }, Object("boxed"), Object(5), new Row()],
    [Object.assign(new Date(0), { toJSON: (key: string) => `date ${key}` })],
  ].flat();
  const long = values.map((v) => (typeof v === "string" ? v.padEnd(40, "é") : v));
  const docs: object[] = [...values, ...long].flatMap((v) => [
    { v },
    { id: 7, 'k"é': v, z: "end" },
  ]);
  docs.push({}, { a: undefined }, new Row(), Object.create(null), { toJSON: () => ({ id: 2 }) });
  docs.push(
    Object.create({ inherited: 1 }),
    { 2: "b", x: "c", 1: "a" },
    { ["__proto__"]: 1, id: 3 },
  );
  for (const doc of docs) {
    expect(text(doc)).toBe(JSON.stringify(doc));
  }
  expect(() => text({ id: 1n })).toThrow(TypeError);
});

test("a document that does not fit is refused, and nothing is cut off", () => {
  const docs = [
    {},
    { id: 12345678, t: "short", u: "é".repeat(50), n: 1.25, q: '"'.repeat(40) },
    [1],
  ];
  for (const doc of docs) {
    const json = JSON.stringify(doc);
    let fitted = 0;
    for (let room = 3; room < 600; room++) {
      const got = text(doc, room);
      if (got !== undefined) {
        expect(got).toBe(json);
        fitted++;
      }
    }
    expect(fitted).toBeGreaterThan(100);
  }
});

test("a command ends right wherever its documents end in the buffer", () => {
  const LIMIT = 16 * 1024 * 1024;
  // Documents that take `size` bytes with their commas. Each text is short for the room that is left,
  // because the buffer grows for one that could need more. Numbers take the last bytes.
  const filled = (size: number) => {
    const docs: object[] = [];
    let left = size;
    const add = (doc: object) => {
      docs.push(doc);
      left -= JSON.stringify(doc).length + 1;
    };
    while (left > 2_000) {
      add({ id: 1, t: "a".repeat(left >> 3) });
    }
    while (left > 36) {
      add({ id: 1_000_000_000 });
    }
    add({ id: 10 ** ((left >> 1) - 9) });
    add({ id: 10 ** (left - 9) });
    expect(left).toBe(0);
    return docs;
  };
  // From small to large, because the buffer is kept.
  for (const size of [64 * 1024, 128 * 1024, 1024 * 1024, LIMIT]) {
    for (let under = 12; under >= -12; under--) {
      const docs = filled(size - '{"docs":['.length - under);
      const got: object[] = [];
      sendDocs(docs, '{"docs":', (command) => {
        expect(command.length).toBeLessThanOrEqual(LIMIT);
        expect(command.at(-1)).toBe(0);
        got.push(...JSON.parse(Buffer.from(command.subarray(0, -1)).toString()).docs);
      });
      expect(got.length).toBe(docs.length);
      expect(Bun.deepEquals(got, docs)).toBe(true);
    }
  }
});
