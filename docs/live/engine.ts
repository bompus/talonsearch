import { EngineStopped, WasmEngine } from "../../packages/talonsearch/src/browser/wasm-engine.ts";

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

interface Answer {
  ok: boolean;
  search: Found;
  error: string;
}

const encoder = new TextEncoder();

/** An index of the examples, which has all its documents from the start. */
export class Engine {
  readonly #module: WebAssembly.Module;
  #engine: WasmEngine | undefined;
  #index = { schema: "", docs: "" };

  constructor(module: WebAssembly.Module) {
    this.#module = module;
  }

  /** Puts these documents in place of all others. Both are JSON. Throws with what is wrong with them. */
  open(schema: string, docs: string): void {
    const engine = working(() => new WasmEngine(this.#module, schema));
    run(engine, `{"op":"upsert","docs":${docs}}`);
    this.#engine = engine;
    this.#index = { schema, docs };
  }

  search(body: object): Found {
    if (!this.#engine) {
      this.open(this.#index.schema, this.#index.docs);
    }
    try {
      return run(this.#engine!, JSON.stringify({ op: "search", ...body })).search;
    } catch (error) {
      if (error instanceof Error && error.cause instanceof EngineStopped) {
        // The next search gets a new one.
        this.#engine = undefined;
      }
      throw error;
    }
  }
}

function run(engine: WasmEngine, command: string): Answer {
  const answer = JSON.parse(working(() => engine.run(encoder.encode(command)))) as Answer;
  if (!answer.ok) {
    throw new Error(answer.error);
  }
  return answer;
}

function working<T>(call: () => T): T {
  try {
    return call();
  } catch (cause) {
    if (cause instanceof EngineStopped) {
      const next = "Undo the last change, or reset the example.";
      throw new Error(`The search engine stopped. ${next}`, { cause });
    }
    throw cause;
  }
}
