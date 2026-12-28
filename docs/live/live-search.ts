import type { Search } from "./code.ts";
import { Engine } from "./engine.ts";
import { toNode, type Tree } from "./tree.ts";
import * as view from "./view.ts";

/** One for all examples of a page. Each has an instance of its own. */
const modules = new Map<string, Promise<WebAssembly.Module>>();

function load(url: string): Promise<WebAssembly.Module> {
  let module = modules.get(url);
  if (!module) {
    module = WebAssembly.compileStreaming(fetch(url));
    modules.set(url, module);
    // The next change tries again.
    module.catch(() => modules.delete(url));
  }
  return module;
}

type Control = HTMLInputElement | HTMLSelectElement;

let examples = 0;

/**
 * `<live-search engine="talonsearch.wasm" search='{"q": "mugs", ...}' typo="blankte">` around what `still` in view.ts
 * makes. That is a whole example without a script. This makes it one to change, and loads the engine with the first
 * change.
 */
class LiveSearch extends HTMLElement {
  readonly #id = `live-search-${++examples}`;
  #engine: Engine | undefined;
  /** What the engine has, as JSON, and the parts of it that the page shows. */
  #index = { schema: "", docs: "" };
  #schema: view.Schema = {};
  #documents = 0;
  /** The documents or the settings are not yet in the engine as they are in the page. */
  #edited = false;
  #typing: ReturnType<typeof setTimeout> | undefined;

  connectedCallback(): void {
    if (this.#index.docs) {
      return;
    }
    const docs = this.#part("pre.docs");
    const schema = this.#part("pre.schema");
    const code = this.#part("pre.code");
    this.#index = { docs: docs.textContent, schema: schema.textContent };
    this.#schema = JSON.parse(this.#index.schema);
    const search: Search = JSON.parse(this.getAttribute("search")!);

    const asked = this.#part(".search pre");
    asked.previousElementSibling!.remove();
    asked.replaceWith(toNode(view.form(this.#id, search, this.getAttribute("typo")!)));
    for (const [old, part] of [
      [docs, "docs"],
      [schema, "schema"],
    ] as const) {
      old.previousElementSibling!.remove();
      old.replaceWith(toNode(view.editor(this.#id, part, this.#index[part])));
    }
    code.before(toNode(view.languageChoice(this.#id)));
    this.#showControls(JSON.parse(this.#index.docs), search);

    this.#part("form").addEventListener("submit", (event) => event.preventDefault());
    this.#part("form").addEventListener("input", () => this.#changed(250));
    this.#part(".try").addEventListener("click", () => this.#tryTypo());
    this.#part(".languages").addEventListener("change", () => this.#showCode());
    for (const part of ["docs", "schema"]) {
      this.#part(`textarea.${part}`).addEventListener("input", () => {
        this.#edited = true;
        this.#changed(250);
      });
    }
  }

  #part<T extends HTMLElement = HTMLElement>(selector: string): T {
    return this.querySelector<T>(selector)!;
  }

  /** A screen reader reads every new answer, so this waits until the typing stops. The engine loads meanwhile. */
  #changed(wait: number): void {
    this.#showCode();
    clearTimeout(this.#typing);
    const loaded = load(this.getAttribute("engine")!);
    loaded.catch(() => {});
    this.#typing = setTimeout(() => void this.#answer(loaded), wait);
  }

  async #answer(loaded: Promise<WebAssembly.Module>): Promise<void> {
    if (!this.#engine) {
      this.#say([["p", {}, "Loading the search engine…"]]);
    }
    let engine: Engine;
    try {
      engine = this.#start(await loaded);
    } catch (error) {
      console.error(error);
      const next = "Check your connection, then change the search to try again.";
      this.#say([["p", {}, `Unable to load the search engine. ${next}`]]);
      this.#part("ol").replaceChildren();
      return;
    }
    if (this.#edited) {
      this.#edited = false;
      this.#open(engine);
    }
    this.#search(engine);
  }

  #start(module: WebAssembly.Module): Engine {
    if (!this.#engine) {
      this.#engine = new Engine(module);
      this.#engine.open(this.#index.schema, this.#index.docs);
    }
    return this.#engine;
  }

  /** Reads the documents and the settings into the engine. After an error, those before it stay. */
  #open(engine: Engine): void {
    const docsText = this.#part<HTMLTextAreaElement>("textarea.docs");
    const schemaText = this.#part<HTMLTextAreaElement>("textarea.schema");
    const wanted = { schema: schemaText.value, docs: docsText.value };
    let input = schemaText;
    try {
      const schema = JSON.parse(wanted.schema);
      if (schema === null || typeof schema !== "object" || Array.isArray(schema)) {
        throw new Error("The settings must be a JSON object, in { }");
      }
      // Without documents first: what goes wrong here is in the settings.
      engine.open(wanted.schema, "[]");
      showError(schemaText, "");
      input = docsText;
      const docs = JSON.parse(wanted.docs);
      if (!Array.isArray(docs)) {
        throw new Error("The documents must be a JSON list, in [ ]");
      }
      engine.open(wanted.schema, wanted.docs);
      showError(docsText, "");
      this.#index = wanted;
      this.#schema = schema;
      this.#showControls(docs, this.#wanted());
    } catch (error) {
      engine.open(this.#index.schema, this.#index.docs);
      const reason = messageOf(error).replace(/\.$/, "");
      const end = reason.endsWith("?") ? "" : ".";
      showError(input, `${reason}${end} The results are still those from before this change.`);
    }
    this.#showCode();
  }

  #search(engine: Engine): void {
    const query = this.#part<HTMLInputElement>(".query");
    let answer: view.Answer;
    try {
      answer = view.ask(engine, this.#wanted(), this.#schema, this.#documents);
      showError(query, "");
    } catch (error) {
      showError(query, messageOf(error));
      return;
    }
    this.#say(view.says(answer));
    this.#part("ol").replaceWith(toNode(view.hits(answer)));
    this.querySelector(".offer")?.remove();
    if (answer.offer) {
      this.#part("ol").before(toNode(view.offer()));
      this.#part(".offer button").addEventListener("click", () => {
        this.#part(".typos").focus();
        this.#part(".typos").click();
      });
    }
  }

  /** Shows what correcting does: a misspelled word, with nothing else that could leave its document out. */
  #tryTypo(): void {
    this.#part<HTMLInputElement>(".query").value = this.getAttribute("typo")!;
    this.#part<HTMLInputElement>(".typos").checked = true;
    for (const control of this.querySelectorAll<Control>(".controls :is(input, select)")) {
      if (control.name !== "sort") {
        control.value = "";
      }
    }
    this.#changed(0);
  }

  /** The search that the form asks for. */
  #wanted(): Search {
    const wanted: Search = {
      q: this.#part<HTMLInputElement>(".query").value,
      filter: {},
      sort: "",
      correct_typos: this.#part<HTMLInputElement>(".typos").checked,
    };
    for (const { name, value } of this.querySelectorAll<Control>(".controls :is(input, select)")) {
      const [kind] = name.split(":", 1);
      const field = name.slice(name.indexOf(":") + 1);
      if (kind === "sort") {
        wanted.sort = value;
      } else if (value !== "") {
        wanted.filter[field] =
          kind === "number"
            ? { max: Number(value) }
            : kind === "boolean"
              ? value === "true"
              : value;
      }
    }
    return wanted;
  }

  #showControls(docs: Record<string, unknown>[], search: Search): void {
    this.#documents = docs.length;
    this.#part(".controls").replaceChildren(
      ...view.controls(this.#schema, docs, search).map(toNode),
    );
  }

  #showCode(): void {
    const language = this.#part<HTMLInputElement>(".languages :checked").value;
    this.#part("pre.code").textContent = view.codeOf(language, this.#wanted());
  }

  #say(trees: Tree[]): void {
    this.#part(".demo-says").replaceChildren(...trees.map(toNode));
  }
}

function showError(input: HTMLElement, message: string): void {
  document.getElementById(input.getAttribute("aria-describedby")!)!.textContent = message;
  input.setAttribute("aria-invalid", String(message !== ""));
}

function messageOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

customElements.define("live-search", LiveSearch);
