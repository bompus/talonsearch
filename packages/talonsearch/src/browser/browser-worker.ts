/** The worker of `browser.ts`: one index in the memory of the engine, and its documents in the browser's
 * storage when it has a name. */
import { type Entries, Gone, type Kept, KeptDocs, type Place } from "./kept-docs.ts";
import {
  EngineStopped,
  loadEngine,
  needsAllStemmers,
  resolveWasmModule,
  startEngine,
  WasmEngine,
} from "./wasm-engine.ts";

/** What the page asks. All JSON is text. */
export type Question =
  | {
      op: "open";
      name: string | undefined;
      schema: string | undefined;
      wasmUrl?: string;
      wasmModule?: WebAssembly.Module;
      cjk?: boolean;
    }
  | { op: "open_bundle"; bytes: ArrayBuffer; cjk?: boolean }
  /** A command that changes nothing. */
  | { op: "read"; command: string }
  | { op: "ids"; request: string }
  /** `upsert` or `delete`, which are kept as they are. */
  | { op: "write"; command: string }
  | { op: "update"; command: string }
  /** The documents of a sync, before the sync itself. */
  | { op: "sync_docs"; sync: number; docs: string }
  | { op: "sync"; sync: number; filter: string; allowEmpty: boolean }
  | { op: "sync_end"; sync: number }
  | { op: "persist" }
  | { op: "memory" };

export type Asked = Question & { id: number };

export type Told =
  | { id: number; ok: true; value: unknown }
  | { id: number; ok: false; error: string; code: string | undefined };

/** What the engine says to a command, but for what only a search has. */
interface Answer {
  ok: boolean;
  code?: string;
  error?: string;
  count?: number;
  sync_id?: string;
}

/** Documents in vain, or entries beside the rewritten ones, that are few enough to leave. */
const FEW = 1000;

const encoder = new TextEncoder();
const decoder = new TextDecoder();

function failure(code: string, message: string, cause?: unknown): Error {
  return Object.assign(new Error(message, { cause }), { code });
}

function checked(answer: string): Answer {
  const parsed = JSON.parse(answer) as Answer;
  if (!parsed.ok) {
    throw failure(parsed.code ?? "error", parsed.error ?? "the search engine gave no reason");
  }
  return parsed;
}

const BUNDLE_MAGIC = "TSBUNDLE";
const BUNDLE_HEADER_BYTES = 24;
const MAX_BUNDLE_TOC_BYTES = 16 * 1024 * 1024;

/**
 * Reads the bundle's JSON TOC header before loading WASM, so that one in English or `none` without Chinese,
 * Japanese or Korean words takes `talonsearch-bundle-en.wasm`.
 */
function bundleNeedsFull(bytes: Uint8Array): boolean {
  if (bytes.byteLength < BUNDLE_HEADER_BYTES) {
    return false;
  }
  for (let i = 0; i < BUNDLE_MAGIC.length; i++) {
    if (bytes[i] !== BUNDLE_MAGIC.charCodeAt(i)) {
      return false;
    }
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const tocLen = view.getUint32(16, true);
  if (tocLen > MAX_BUNDLE_TOC_BYTES || BUNDLE_HEADER_BYTES + tocLen > bytes.byteLength) {
    return false;
  }
  try {
    const toc = JSON.parse(
      decoder.decode(bytes.subarray(BUNDLE_HEADER_BYTES, BUNDLE_HEADER_BYTES + tocLen)),
    ) as { schema?: { language?: unknown }; cjk?: unknown };
    const lang = toc.schema?.language;
    return toc.cjk !== false || (typeof lang === "string" && lang !== "english" && lang !== "none");
  } catch {
    return false;
  }
}
class Index {
  #module: WebAssembly.Module;
  #full: boolean;
  readonly #customModule: boolean;
  readonly #name: string | undefined;
  readonly #readOnly: boolean;
  #schema: string;
  #docs: KeptDocs | undefined;
  /** Tells the other tabs that there are new entries. */
  #others: BroadcastChannel | undefined;
  /** Not there while the documents are read again. */
  #engine: WasmEngine | undefined;
  #place: Place | undefined;
  /** Why nothing works any more. */
  #failed: Error | undefined;
  /** Whatever changes the index waits for what came before it. */
  #last: Promise<unknown> = Promise.resolve();
  #willFollow = false;
  #few = FEW;
  readonly #syncs = new Map<number, string[]>();

  constructor(
    module: WebAssembly.Module,
    full: boolean,
    customModule: boolean,
    name: string | undefined,
    schema: string,
    readOnly = false,
  ) {
    this.#module = module;
    this.#full = full;
    this.#customModule = customModule;
    this.#name = name;
    this.#readOnly = readOnly;
    this.#schema = schema;
  }

  static async open(
    name: string | undefined,
    schema: string | undefined,
    wasmUrl?: string,
    wasmModule?: WebAssembly.Module,
    cjk = false,
  ): Promise<Index> {
    const customModule = wasmModule !== undefined || wasmUrl !== undefined;
    const full = customModule || cjk || needsAllStemmers(schema);
    const module = await resolveWasmModule({ full, wasmUrl, wasmModule }).catch((e: unknown) => {
      throw failure("engine_stopped", `the search engine did not start: ${String(e)}`, e);
    });
    const index = new Index(module, full, customModule, name, schema ?? "");
    // Before anything is kept, as it checks the schema.
    index.#engine = startEngine(module, index.#schema, cjk);
    if (name !== undefined) {
      await index.#openKept(name, schema);
    }
    return index;
  }

  static async openBundle(buffer: ArrayBuffer, cjk = false): Promise<Index> {
    const bytes = new Uint8Array(buffer);
    const full = cjk || bundleNeedsFull(bytes);
    const module = await loadEngine("bundle", full).catch((e: unknown) => {
      throw failure("engine_stopped", `the search engine did not start: ${String(e)}`, e);
    });
    const index = new Index(module, full, false, undefined, "", true);
    index.#engine = WasmEngine.fromBundle(module, bytes);
    return index;
  }

  async #ensureModuleForSchema(schema: string): Promise<void> {
    if (!this.#customModule && !this.#full && needsAllStemmers(schema)) {
      this.#module = await loadEngine("documents", true).catch((e: unknown) => {
        throw failure("engine_stopped", `the search engine did not start: ${String(e)}`, e);
      });
      this.#full = true;
    }
  }

  async #openKept(name: string, schema: string | undefined): Promise<void> {
    if (typeof indexedDB === "undefined") {
      throw failure("storage_unavailable", "this browser has no IndexedDB here");
    }
    const requestedStrict = parseSchemaObject(schema).require_customer_filter === true;
    const { docs, about } = await KeptDocs.open(
      name,
      this.#schema,
      () => {
        this.#end(goneError(name));
      },
      requestedStrict,
    ).catch((e: unknown) => {
      throw storageError(e, name);
    });
    this.#docs = docs;
    const keptSchema = parseSchemaObject(about.schema);
    const keptStrict = keptSchema.require_customer_filter === true;
    const keptCustomer = customerFieldName(keptSchema.fields);
    if (schema === undefined) {
      this.#schema = about.schema;
    } else {
      const given = parseSchemaObject(schema);
      if (keptStrict) {
        if (given.require_customer_filter === false) {
          docs.close();
          throw failure(
            "schema_changed",
            `the kept index \`${name}\` was created with \`require_customer_filter\`; delete it to turn it off`,
          );
        }
        if (Object.hasOwn(given, "fields")) {
          const givenCustomer = customerFieldName(given.fields);
          if (givenCustomer !== keptCustomer) {
            docs.close();
            throw failure(
              "schema_changed",
              `the kept index \`${name}\` was created with customer field \`${keptCustomer ?? "none"}\`, not \`${givenCustomer ?? "none"}\`; delete and recreate it to change it`,
            );
          }
        }
        this.#schema =
          given.require_customer_filter === true
            ? schema
            : JSON.stringify({ ...given, require_customer_filter: true });
      } else if (given.require_customer_filter === true) {
        docs.close();
        throw failure(
          "schema_changed",
          `the kept index \`${name}\` was created without \`require_customer_filter\`; delete and recreate it to turn it on`,
        );
      } else {
        this.#schema = schema;
      }
    }
    await this.#ensureModuleForSchema(this.#schema);
    this.#others = new BroadcastChannel(`talonsearch:${name}`);
    this.#others.onmessage = () => this.#follow();
    await this.#inTurn(async () => {
      await this.#load();
      if (about.schema !== this.#schema) {
        // All documents fit, so from now on these settings count.
        await this.#change(() => undefined, this.#schema);
      }
    });
  }

  /** What `read` finds, once there is something to read. */
  async read<T>(read: (engine: WasmEngine) => T): Promise<T> {
    while (!this.#engine && !this.#failed) {
      // Someone restarts it.
      await this.#last;
    }
    if (this.#failed) {
      throw this.#failed;
    }
    const engine = this.#engine!;
    try {
      return read(engine);
    } catch (e) {
      this.#replaceIfStopped(e, engine);
      throw this.#explained(e);
    }
  }

  #replaceIfStopped(e: unknown, engine: WasmEngine | undefined): void {
    if (e instanceof EngineStopped && this.#engine === engine) {
      this.#engine = undefined;
      this.#place = undefined;
      if (!this.#docs) {
        this.#end(
          failure("engine_stopped", "the search engine stopped, and its index was only in memory"),
        );
        return;
      }
      this.#inTurn(() => {
        if (this.#engine) {
          return Promise.resolve();
        }
        return this.#restart();
      }).catch(() => {});
    }
  }

  #assertWritable(): void {
    if (this.#readOnly) {
      throw failure("read_only", "bundle index is read-only");
    }
  }

  write(command: string): Promise<string> {
    if (this.#readOnly) {
      return Promise.reject(failure("read_only", "bundle index is read-only"));
    }
    const bytes = encoder.encode(command);
    return this.#write((engine) => {
      const answer = engine.run(bytes);
      const { count } = checked(answer);
      return { answer, changes: count ? [bytes] : [] };
    });
  }

  update(command: string): Promise<string> {
    if (this.#readOnly) {
      return Promise.reject(failure("read_only", "bundle index is read-only"));
    }
    const bytes = encoder.encode(command);
    return this.#write((engine) => {
      if (this.#docs) {
        engine.note(false);
      }
      try {
        const answer = engine.run(bytes);
        checked(answer);
        return { answer, changes: this.#docs ? engine.changes() : [] };
      } catch (e) {
        if (!(e instanceof EngineStopped)) {
          engine.clearChanges();
        }
        throw e;
      }
    });
  }

  addToSync(sync: number, docs: string): void {
    this.#assertWritable();
    const batches = this.#syncs.get(sync);
    if (batches) {
      batches.push(docs);
    } else {
      this.#syncs.set(sync, [docs]);
    }
  }

  endSync(sync: number): void {
    this.#syncs.delete(sync);
  }

  sync(sync: number, filter: string, allowEmpty: boolean): Promise<string> {
    if (this.#readOnly) {
      this.#syncs.delete(sync);
      return Promise.reject(failure("read_only", "bundle index is read-only"));
    }
    const batches = this.#syncs.get(sync) ?? [];
    this.#syncs.delete(sync);
    return this.#write((engine) => {
      if (this.#docs) {
        engine.note(true);
      }
      const run = (command: string): string => {
        const answer = engine.run(encoder.encode(command));
        checked(answer);
        return answer;
      };
      let id: string | undefined;
      try {
        const begun = checked(run(`{"op":"sync_begin","filter":${filter}}`));
        id = JSON.stringify(begun.sync_id);
        for (let i = 0; i < batches.length; i++) {
          const docs = batches[i];
          batches[i] = "";
          run(`{"op":"sync_put","sync_id":${id},"docs":${docs}}`);
        }
        batches.length = 0;
        const answer = run(`{"op":"sync_commit","sync_id":${id},"allow_empty":${allowEmpty}}`);
        return { answer, changes: this.#docs ? engine.changes() : [] };
      } catch (e) {
        batches.length = 0;
        if (!(e instanceof EngineStopped)) {
          if (id !== undefined) {
            engine.run(encoder.encode(`{"op":"sync_abort","sync_id":${id}}`));
          }
          engine.clearChanges();
        }
        throw e;
      }
    });
  }

  persist(): Promise<void> {
    return this.#inTurn(async () => {
      this.#assertWritable();
      const docs = this.#docs;
      if (!docs) {
        throw new Error("this index is only in memory; `openOrCreate` keeps one");
      }
      const kept = await docs.begin("readwrite", "strict");
      kept.setAbout(await kept.about());
      await kept.finished;
    });
  }

  /** Does the work after all other changes, unless the index has ended. */
  #inTurn<T>(work: () => Promise<T>): Promise<T> {
    const result = this.#last.then(async () => {
      if (this.#failed) {
        throw this.#failed;
      }
      try {
        return await work();
      } catch (e) {
        if (e instanceof Gone) {
          this.#end(goneError(this.#name ?? ""));
        }
        throw this.#explained(e);
      }
    });
    this.#last = result.catch(() => {});
    return result;
  }

  #write(
    work: (engine: WasmEngine) => { answer: string; changes: Iterable<Uint8Array> },
  ): Promise<string> {
    const result = this.#inTurn(() => this.#change(work));
    result.then(
      () => this.#inTurn(() => this.#tidy()).catch(() => {}),
      () => {},
    );
    return result;
  }

  /**
   * Makes a change to the index and keeps it, both or neither. The transaction holds off the writes of other
   * tabs until it has ended.
   */
  async #change<T extends { answer: string; changes: Iterable<Uint8Array> } | undefined>(
    work: (engine: WasmEngine) => T,
    schema?: string,
  ): Promise<string> {
    if (!this.#docs) {
      if (!this.#engine) {
        throw failure(
          "engine_stopped",
          "the search engine stopped, and its index was only in memory",
        );
      }
      try {
        return work(this.#engine)?.answer ?? "";
      } catch (e) {
        if (e instanceof EngineStopped) {
          await this.#restart();
        }
        throw e;
      }
    }
    const docs = this.#docs;
    const kept = await docs.begin("readwrite");
    let before: number | undefined;
    try {
      const about = await this.#catchUp(() => Promise.resolve(kept), schema !== undefined);
      const engine = this.#engine!;
      before = engine.slots;
      const result = work(engine);
      before = -1;
      let { last } = about;
      for (const command of result?.changes ?? []) {
        last += 1;
        await kept.add(command, last);
      }
      if (last !== about.last || schema !== undefined) {
        if (schema !== undefined) {
          const keptAbout = parseSchemaObject(about.schema);
          const nextSchema = parseSchemaObject(schema);
          const keptStrict = keptAbout.require_customer_filter === true;
          const nextStrict = nextSchema.require_customer_filter === true;
          if (keptStrict !== nextStrict) {
            throw failure(
              "schema_changed",
              keptStrict
                ? `the kept index \`${this.#name}\` was created with \`require_customer_filter\`; delete it to turn it off`
                : `the kept index \`${this.#name}\` was created without \`require_customer_filter\`; delete and recreate it to turn it on`,
            );
          }
          if (
            keptStrict &&
            customerFieldName(keptAbout.fields) !== customerFieldName(nextSchema.fields)
          ) {
            throw failure(
              "schema_changed",
              `the kept index \`${this.#name}\` changed its \`customer\` field; delete and recreate it to change it`,
            );
          }
        }
        kept.setAbout({ ...about, last, schema: schema ?? about.schema });
      }
      await kept.finished;
      this.#place = { at: last, to: about.rewritten.to };
      if (last !== about.last) {
        this.#others?.postMessage("changed");
      }
      return result?.answer ?? "";
    } catch (e) {
      kept.abort();
      const engine = this.#engine;
      // It has something that is not kept, or nothing of use.
      if (e instanceof EngineStopped || (before !== undefined && engine?.slots !== before)) {
        await this.#restart();
      }
      throw e;
    }
  }

  /** Reads the documents again into a new engine, after the old one was lost or has what is not kept. */
  async #restart(): Promise<void> {
    this.#engine = undefined;
    this.#place = undefined;
    if (!this.#docs) {
      this.#end(
        failure("engine_stopped", "the search engine stopped, and its index was only in memory"),
      );
      return;
    }
    try {
      await this.#load();
    } catch (e) {
      this.#end(this.#explained(e));
    }
  }

  /** Reads all documents into a new engine, while the one before still answers. */
  async #load(): Promise<void> {
    const docs = this.#docs!;
    const before = this.#place;
    this.#place = undefined;
    try {
      await this.#catchUp(() => docs.begin("readonly"), true);
    } catch (e) {
      this.#place = before;
      throw e;
    }
  }

  /** Runs the entries that this tab has not read yet, from one transaction or from one for each part. */
  async #catchUp(
    begin: () => Promise<Kept>,
    anySchema = false,
  ): Promise<{
    last: number;
    schema: string;
    id: string;
    rewritten: { from: number; to: number };
  }> {
    let place = this.#engine ? this.#place : undefined;
    let engine = place && this.#engine;
    for (;;) {
      const entries: Entries | undefined = await this.#docs!.read(await begin(), place);
      if (this.#failed) {
        throw this.#failed;
      }
      if (engine?.isStopped) {
        place = undefined;
        engine = undefined;
        continue;
      }
      if (!entries) {
        place = undefined;
        engine = undefined;
        continue;
      }
      const { about, commands } = entries;
      if (about.schema !== this.#schema && !anySchema) {
        throw failure(
          "schema_changed",
          `another tab has opened \`${this.#name}\` with other settings; load this page again`,
        );
      }
      if (!engine) {
        await this.#ensureModuleForSchema(this.#schema);
        engine = new WasmEngine(this.#module, this.#schema);
      }
      for (const command of commands) {
        const answer = engine.run(command);
        try {
          checked(answer);
        } catch (e) {
          throw failure(
            "schema_changed",
            `the kept documents of \`${this.#name}\` do not fit this schema: ${(e as Error).message}`,
            e,
          );
        }
      }
      place = entries.place;
      if (entries.isLast) {
        this.#engine = engine;
        this.#place = place;
        return about;
      }
    }
  }

  /** Reads what another tab has written. */
  #follow(): void {
    if (this.#willFollow || this.#failed) {
      return;
    }
    this.#willFollow = true;
    this.#inTurn(async () => {
      this.#willFollow = false;
      const docs = this.#docs!;
      const engine = this.#engine;
      try {
        await this.#catchUp(() => docs.begin("readonly"));
      } catch (e) {
        this.#replaceIfStopped(e, engine);
        throw e;
      }
      // The next write tells the page what is wrong. Until then it finds what it has.
    }).catch(() => {});
  }

  /** Once most of what is in memory or kept is in vain, makes both anew. */
  async #tidy(): Promise<void> {
    const engine = this.#engine;
    if (!engine) {
      return;
    }
    const { documents, slots } = engine;
    const inVain = slots - documents;
    const isWasteful = inVain > Math.max(documents, this.#few);
    const entries = this.#place ? this.#place.at - this.#place.to : 0;
    // One document at a time makes as many entries as documents, which are slow to read.
    if (!isWasteful && entries <= Math.max(documents / 2, this.#few)) {
      return;
    }
    try {
      if (this.#docs) {
        await this.#rewrite(this.#docs, engine);
      }
      if (isWasteful) {
        await this.#rebuild(engine);
      }
      this.#few = FEW;
    } catch {
      // There was no room for both. It works as it is, so do not try again soon.
      this.#few = 2 * Math.max(inVain, entries);
    }
  }

  async #rewrite(docs: KeptDocs, engine: WasmEngine): Promise<void> {
    const kept = await docs.begin("readwrite");
    try {
      const about = await kept.about();
      if (about.last !== this.#place?.at || about.schema !== this.#schema) {
        // Another tab has written meanwhile, and will do this itself.
        kept.abort();
        return;
      }
      kept.deleteEntries();
      const from = about.last;
      let to = from;
      for (const command of engine.allDocuments()) {
        to += 1;
        await kept.add(command, to);
      }
      kept.setAbout({ ...about, last: to, rewritten: { from, to } });
      await kept.finished;
      this.#place = { at: to, to };
    } catch (e) {
      kept.abort();
      throw e;
    }
  }

  async #rebuild(engine: WasmEngine): Promise<void> {
    if (this.#docs) {
      await this.#load();
      return;
    }
    const next = new WasmEngine(this.#module, this.#schema);
    for (const command of engine.allDocuments()) {
      checked(next.run(command));
      // Lets searches in between.
      await new Promise((resolve) => setTimeout(resolve));
      if (this.#failed) {
        return;
      }
    }
    if (!this.#failed) {
      this.#engine = next;
    }
  }

  #end(why: Error): void {
    this.#failed ??= why;
    this.#engine = undefined;
    this.#docs?.close();
    this.#others?.close();
  }

  /** The error for the page. */
  #explained(e: unknown): Error {
    if (this.#failed) {
      return this.#failed;
    }
    if (e instanceof EngineStopped) {
      return failure("engine_stopped", "the search engine stopped, probably for lack of memory", e);
    }
    return e instanceof Error && "code" in e && typeof e.code === "string"
      ? e
      : e instanceof DOMException || e instanceof Gone
        ? storageError(e, this.#name ?? "")
        : (e as Error);
  }
}

function parseSchemaObject(raw: string | undefined): Record<string, unknown> {
  if (!raw) {
    return {};
  }
  try {
    const parsed: unknown = JSON.parse(raw);
    return typeof parsed === "object" && parsed !== null ? (parsed as Record<string, unknown>) : {};
  } catch {
    return {};
  }
}

function customerFieldName(fields: unknown): string | undefined {
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) {
    return undefined;
  }
  let found: string | undefined;
  for (const [name, spec] of Object.entries(fields)) {
    const words =
      typeof spec === "string"
        ? spec
        : typeof spec === "object" &&
            spec !== null &&
            typeof (spec as { is?: unknown }).is === "string"
          ? (spec as { is: string }).is
          : undefined;
    if (words?.trim().split(/\s+/).includes("customer")) {
      found = name;
    }
  }
  return found;
}

function goneError(name: string): Error {
  return failure("index_deleted", `the kept index \`${name}\` was deleted; open it again`);
}

function storageError(e: unknown, name: string): Error {
  if (e instanceof Gone) {
    return goneError(name);
  }
  const { name: kind, message } = e as Error;
  return kind === "QuotaExceededError"
    ? failure("storage_full", "the browser has no more room for this site; nothing was written", e)
    : failure("storage_unavailable", `the browser's storage failed: ${kind}: ${message}`, e);
}

const page = globalThis as unknown as {
  onmessage: (event: MessageEvent<Asked>) => void;
  postMessage(told: Told, transfer: Transferable[]): void;
};
let opened: Promise<Index> | undefined;

async function answer(asked: Asked): Promise<unknown> {
  if (asked.op === "open") {
    opened = Index.open(asked.name, asked.schema, asked.wasmUrl, asked.wasmModule, asked.cjk);
    await opened;
    return undefined;
  }
  if (asked.op === "open_bundle") {
    opened = Index.openBundle(asked.bytes, asked.cjk);
    await opened;
    return undefined;
  }
  const index = await opened!;
  switch (asked.op) {
    case "read":
      return index.read((engine) => engine.run(encoder.encode(asked.command)));
    case "ids":
      return index.read((engine) => engine.searchIds(encoder.encode(asked.request)));
    case "write":
      return index.write(asked.command);
    case "update":
      return index.update(asked.command);
    case "sync_docs":
      return index.addToSync(asked.sync, asked.docs);
    case "sync":
      return index.sync(asked.sync, asked.filter, asked.allowEmpty);
    case "sync_end":
      return index.endSync(asked.sync);
    case "persist":
      return index.persist();
    case "memory":
      return index.read((engine) => engine.memoryBytes);
  }
}

page.onmessage = ({ data }) => {
  answer(data).then(
    (value) =>
      page.postMessage(
        { id: data.id, ok: true, value },
        value instanceof ArrayBuffer ? [value] : [],
      ),
    (e: unknown) => {
      const { message, code } = e as Error & { code?: string };
      page.postMessage({ id: data.id, ok: false, error: message, code }, []);
    },
  );
};
