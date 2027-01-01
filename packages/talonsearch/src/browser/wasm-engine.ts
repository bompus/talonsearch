/** `crates/talonsearch-wasm`, which says what each function does. */
interface Exports {
  memory: WebAssembly.Memory;
  room(bytes: number): number;
  open(): number;
  open_bundle(): number;
  run(): number;
  search_ids(): number;
  answer_bytes(): number;
  documents(): number;
  slots(): number;
  note(deleted: number): void;
  clear_changes(): void;
  changes(): number;
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

/** An engine that ended in the middle of its work. Its memory can be half written, so it takes no more calls. */
export class EngineStopped extends Error {}

export function needsAllStemmers(schema: string | undefined): boolean {
  if (!schema) {
    return false;
  }
  try {
    const parsed = JSON.parse(schema) as { language?: unknown };
    return (
      typeof parsed.language === "string" &&
      parsed.language !== "english" &&
      parsed.language !== "none"
    );
  } catch {
    return false;
  }
}

export async function compileWasm(url: URL | string): Promise<WebAssembly.Module> {
  try {
    return await WebAssembly.compileStreaming(fetch(url));
  } catch {
    // Also when the server does not say that it is `application/wasm`.
    const response = await fetch(url);
    if (!response.ok) {
      throw new Error(`${String(url)} answered with ${response.status}`);
    }
    return WebAssembly.compile(await response.arrayBuffer());
  }
}

/**
 * Loads the smallest engine for the work: one for documents that the page adds, or one for a `.tsb` bundle.
 * `full` takes the one for every language, with Chinese, Japanese and Korean.
 */
export async function loadEngine(
  reads: "documents" | "bundle",
  full: boolean,
): Promise<WebAssembly.Module> {
  // Keep each `new URL(..., import.meta.url)` literal, so that bundlers emit all four `.wasm` files.
  const [fullUrl, enUrl] =
    reads === "bundle"
      ? [
          new URL("../talonsearch-bundle.wasm", import.meta.url),
          new URL("../talonsearch-bundle-en.wasm", import.meta.url),
        ]
      : [
          new URL("../talonsearch.wasm", import.meta.url),
          new URL("../talonsearch-en.wasm", import.meta.url),
        ];
  if (full) {
    return compileWasm(fullUrl);
  }
  try {
    return await compileWasm(enUrl);
  } catch {
    // Fall back to the one for every language if the host serves only that.
    return compileWasm(fullUrl);
  }
}

export async function resolveWasmModule(opts: {
  full: boolean;
  wasmUrl?: string;
  wasmModule?: WebAssembly.Module;
}): Promise<WebAssembly.Module> {
  if (opts.wasmModule !== undefined) {
    return opts.wasmModule;
  }
  if (opts.wasmUrl !== undefined) {
    return compileWasm(opts.wasmUrl);
  }
  return loadEngine("documents", opts.full);
}

/**
 * Instantiates a `WasmEngine`, wrapping non-engine startup failures with `code: "engine_stopped"`. With `cjk`,
 * the engine has to search inside Chinese, Japanese and Korean text, which one from `wasmUrl` may not do.
 */
export function startEngine(module: WebAssembly.Module, schema: string, cjk: boolean): WasmEngine {
  if (cjk && !WebAssembly.Module.exports(module).some(({ name }) => name === "splits_cjk")) {
    throw Object.assign(
      new Error(
        "`cjk` needs an engine that searches Chinese, Japanese and Korean text, and the one given cannot; take talonsearch.wasm",
      ),
      { code: "invalid_request" },
    );
  }
  try {
    return new WasmEngine(module, schema);
  } catch (e) {
    if (e instanceof Error && "code" in e && typeof e.code === "string") {
      throw e;
    }
    throw Object.assign(new Error(`the search engine did not start: ${String(e)}`, { cause: e }), {
      code: "engine_stopped",
    });
  }
}

/** The engine in WebAssembly, with one index in its memory. */
export class WasmEngine {
  readonly #exports: Exports;
  #stopped: EngineStopped | undefined;

  /** `schema` is JSON, or empty for an index without settings. */
  constructor(module: WebAssembly.Module, schema: string | Uint8Array) {
    this.#exports = new WebAssembly.Instance(module).exports as unknown as Exports;
    const raw =
      typeof schema === "string"
        ? this.#ask("open", encoder.encode(schema))
        : this.#ask("open_bundle", schema);
    const answer = JSON.parse(decoder.decode(raw)) as {
      ok: boolean;
      code: string;
      error: string;
    };
    if (!answer.ok) {
      throw Object.assign(new Error(answer.error), { code: answer.code });
    }
  }

  /** Opens a pre-built single-file read-only `.tsb` bundle directly in memory. */
  static fromBundle(module: WebAssembly.Module, bytes: Uint8Array): WasmEngine {
    return new WasmEngine(module, bytes);
  }

  /** Runs a command as the C library takes it. Both are JSON. */
  run(command: Uint8Array): string {
    return decoder.decode(this.#ask("run", command));
  }

  /** What `readIds` reads. */
  searchIds(request: Uint8Array): ArrayBuffer {
    return this.#ask("search_ids", request).slice().buffer;
  }

  /** How many documents can be found. */
  get documents(): number {
    return this.#call((e) => e.documents() >>> 0);
  }

  /** The same with those that were replaced or deleted, whose memory is still in use. */
  get slots(): number {
    return this.#call((e) => e.slots() >>> 0);
  }

  get memoryBytes(): number {
    return this.#exports.memory.buffer.byteLength;
  }

  get isStopped(): boolean {
    return this.#stopped !== undefined;
  }

  /** Call it before a write whose `changes` you need. */
  note(deleted: boolean): void {
    this.#call((e) => e.note(deleted ? 1 : 0));
  }

  /** Clears any noted checkpoint or unfinished change stream. */
  clearChanges(): void {
    if (!this.#stopped) {
      this.#call((e) => e.clear_changes());
    }
  }

  /** What was written since `note`, or without it all documents, as commands for another index. */
  *changes(): Generator<Uint8Array<ArrayBuffer>> {
    try {
      for (;;) {
        const command = this.#ask("changes", new Uint8Array());
        if (command.length === 0) {
          return;
        }
        yield command.slice();
      }
    } finally {
      this.clearChanges();
    }
  }

  /** Every live document in the index, ignoring any earlier `note` or aborted stream. */
  *allDocuments(): Generator<Uint8Array<ArrayBuffer>> {
    this.clearChanges();
    yield* this.changes();
  }

  /** The answer is in the engine's memory, so read or copy it before the next call. */
  #ask(
    what: "open" | "open_bundle" | "run" | "search_ids" | "changes",
    question: Uint8Array,
  ): Uint8Array {
    return this.#call((e) => {
      // `room` and the call can move the memory, so look at `buffer` after each. JavaScript gets a place above
      // 2 GiB as a negative number, which `>>>` corrects.
      const place = e.room(question.length) >>> 0;
      new Uint8Array(e.memory.buffer).set(question, place);
      const at = e[what]() >>> 0;
      return new Uint8Array(e.memory.buffer, at, e.answer_bytes() >>> 0);
    });
  }

  #call<T>(call: (e: Exports) => T): T {
    if (this.#stopped) {
      throw this.#stopped;
    }
    try {
      return call(this.#exports);
    } catch (cause) {
      this.#stopped = new EngineStopped("the search engine stopped", { cause });
      throw this.#stopped;
    }
  }
}
