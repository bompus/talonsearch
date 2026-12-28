import { afterAll, beforeAll, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import table from "../../../conformance/several-indexes.json";
import { TalonHttpClient } from "../src/http.ts";
import { TalonNativeIndex as BunNativeIndex } from "../src/native-bun.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { AnyDoc, DocId, IndexesSearchResponse, IndexSchema, QueryKind } from "../src/types.ts";
import { addressOf } from "./address.ts";

type Case = {
  indexes: string[];
  q?: string;
  query?: QueryKind;
  options?: object;
  hits?: [string, number][];
  total?: number;
  title?: string;
  similar_words?: object[];
  completions?: string[];
  error?: string;
};
type Found = IndexesSearchResponse<AnyDoc, DocId>;
interface Client {
  search(names: string[], query: string | QueryKind, options?: object): Promise<Found>;
  complete(names: string[], query: string, options?: object): Promise<string[]>;
}

let dir = "";
let daemon: ChildProcess;
const clients: Record<string, Client> = {};
const open: { close(): void }[] = [];

beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_several_clients_"));
  const bin = path.resolve(import.meta.dir, "../../../target/release/talonsearchd");
  const args = ["--data-dir", path.join(dir, "served"), "--http", "127.0.0.1:0"];
  const unix = path.join(dir, "s.sock");
  const socket = process.platform === "win32" ? [] : ["--http-unix", unix];
  daemon = spawn(bin, [...args, ...socket], { stdio: ["ignore", "ignore", "pipe"] });
  const http = new TalonHttpClient({ baseUrl: `http://${await addressOf(daemon)}` });
  const indexes = Object.entries(table.indexes) as [
    string,
    { schema: IndexSchema; docs: AnyDoc[] },
  ][];
  for (const [name, { schema, docs }] of indexes) {
    await http.createIndex(name, { schema });
    await http.upsert(name, docs);
  }
  const over = (client: TalonHttpClient): Client => ({
    search: (names, query, options) => client.searchIndexes<AnyDoc, DocId>(names, query, options),
    complete: (names, query, options) => client.completeIndexes(names, query, options),
  });
  clients["HTTP"] = over(http);
  if (socket.length > 0) {
    clients["a socket"] = over(new TalonHttpClient({ unix }));
  }
  for (const [label, Index] of [
    ["the process", TalonNativeIndex],
    ["the process of Bun", BunNativeIndex],
  ] as const) {
    const opened = Object.fromEntries(
      indexes.map(([name, { schema, docs }]) => {
        const at = path.join(dir, `${label}-${name}`);
        const index = Index.createEmpty<AnyDoc, DocId>(at, { schema });
        index.upsert(docs);
        open.push(index);
        return [name, index];
      }),
    );
    const named = (names: string[]) => Object.fromEntries(names.map((n) => [n, opened[n]!]));
    clients[label] = {
      search: async (names, query, options) => Index.searchIndexes(named(names), query, options),
      complete: async (names, query, options) =>
        Index.completeIndexes(named(names), query, options),
    };
  }
});

afterAll(() => {
  open.forEach((index) => index.close());
  daemon.kill();
  fs.rmSync(dir, { recursive: true, force: true });
});

test("every way to search several indexes gives what the table says", async () => {
  for (const [label, client] of Object.entries(clients)) {
    const isKnown = (c: Case) => c.indexes.every((name) => name in table.indexes);
    const cases = (all: unknown[]) =>
      (all as Case[]).filter((c) => label === "HTTP" || label === "a socket" || isKnown(c));
    for (const c of cases(table.searches)) {
      const what = `${label}: ${JSON.stringify(c)}`;
      const asked = client.search(c.indexes, c.query ?? c.q ?? "", c.options);
      if (c.error) {
        expect(String(await asked.catch((e: unknown) => e)), what).toContain(c.error);
        continue;
      }
      const found = await asked;
      expect(
        found.hits.map((h) => [h.index, h.id]),
        what,
      ).toEqual(c.hits!);
      expect(found.total_hits, what).toBe(c.total ?? c.hits!.length);
      expect(found.similar_words, what).toEqual(c.similar_words as Found["similar_words"]);
      expect(found.hits[0]?.highlighted_title, what).toBe(c.title);
    }
    for (const c of cases(table.completions)) {
      const what = `${label}: ${JSON.stringify(c)}`;
      const asked = client.complete(c.indexes, c.q!, c.options);
      if (c.error) {
        expect(String(await asked.catch((e: unknown) => e)), what).toContain(c.error);
      } else {
        expect(await asked, what).toEqual(c.completions!);
      }
    }
  }
});

test("refuses what a search in one index refuses", async () => {
  const undef = { filter: { shop: undefined } };
  for (const [label, client] of Object.entries(clients)) {
    const names = ["y2025", "y2026"];
    for (const options of [{ limt: 3 }, undef, { filter: { tenant_id: undefined } }]) {
      const why: unknown = await client.search(names, "overtime", options).catch((e: unknown) => e);
      expect(why, `${label} ${Object.keys(options)}`).toBeInstanceOf(Error);
      expect(String(why)).toMatch(/limit|shop|tenant_id/);
    }
    await expect(client.complete(names, "over", undef)).rejects.toThrow("shop");
  }
});

test("more indexes than a search takes are refused before anything is done with them", () => {
  const index = TalonNativeIndex.createEmpty(path.join(dir, "many"));
  open.push(index);
  for (const count of [0, 65, 66, 200_000]) {
    const many = Object.fromEntries(Array.from({ length: count }, (_, i) => [`i${i}`, index]));
    const refusal = `a search takes 1 to 64 indexes; this one names ${count}`;
    expect(() => TalonNativeIndex.searchIndexes(many, "mug")).toThrow(refusal);
    expect(() => TalonNativeIndex.completeIndexes(many, "mu")).toThrow(refusal);
  }
});

test("a closed index is named", () => {
  const index = TalonNativeIndex.createEmpty(path.join(dir, "closed"));
  index.close();
  expect(() => TalonNativeIndex.searchIndexes({ gone: index }, "mug")).toThrow(
    "index 'gone' is closed",
  );
});

test("an index that the request itself closes is not searched", () => {
  const index = TalonNativeIndex.createEmpty(path.join(dir, "closing"));
  const query = {
    kind: "prefix" as const,
    prefix: "mu",
    toJSON() {
      index.close();
      return { kind: "prefix", prefix: "mu" };
    },
  };
  expect(() => TalonNativeIndex.searchIndexes({ gone: index }, query)).toThrow(
    "index 'gone' is closed",
  );
});
