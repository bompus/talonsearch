/** The engine of `crates/talonsearch-wasm`, which says how a question and its answer are passed. */
interface Exports {
  memory: WebAssembly.Memory;
  room(bytes: number): number;
  open(): number;
  search(): number;
  answer_bytes(): number;
}

export interface Hit {
  id: number | string;
  score: number;
  highlighted_title?: string;
  snippet?: string;
  doc?: Record<string, unknown>;
}

export interface Found {
  hits: Hit[];
  total_hits: number;
  similar_words?: { word: string; similar: string[] }[];
}

type Answer = { ok: true; search: Found } | { ok: false; error: string };

export class Engine {
  readonly #module: WebAssembly.Module;
  #exports: Exports | undefined;
  #index = "";

  constructor(module: WebAssembly.Module) {
    this.#module = module;
  }

  /** Puts these documents in place of all others. Both are JSON. Throws with what is wrong with them. */
  open(schema: string, docs: string): void {
    const index = `{"schema":${schema},"docs":${docs}}`;
    this.#ask("open", index);
    this.#index = index;
  }

  search(body: unknown): Found {
    if (!this.#exports) {
      this.#ask("open", this.#index);
    }
    const answer = this.#ask("search", JSON.stringify(body));
    return answer.search;
  }

  #ask(what: "open" | "search", question: string): Answer & { ok: true } {
    const engine = (this.#exports ??= new WebAssembly.Instance(this.#module)
      .exports as unknown as Exports);
    let answer: Answer;
    try {
      const bytes = new TextEncoder().encode(question);
      // `room` can move the memory, so look at `buffer` after it.
      const place = engine.room(bytes.length);
      new Uint8Array(engine.memory.buffer, place, bytes.length).set(bytes);
      const at = engine[what]();
      answer = JSON.parse(
        new TextDecoder().decode(new Uint8Array(engine.memory.buffer, at, engine.answer_bytes())),
      );
    } catch (error) {
      // Its memory can be half written. The next question gets a new instance.
      this.#exports = undefined;
      throw new Error("The search engine stopped. Undo the last change, or reset the example.", {
        cause: error,
      });
    }
    if (!answer.ok) {
      throw new Error(answer.error);
    }
    return answer;
  }
}
