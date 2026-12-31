/** The built package in Chromium, Firefox and WebKit. */
import path from "node:path";
import { type Browser, type BrowserType, chromium, firefox, webkit } from "playwright-core";

const DIST = path.resolve(import.meta.dir, "../dist");

/** What a page that loads the package from its own site needs to allow. */
const HEADERS = {
  "content-security-policy":
    "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'",
};

/**
 * What goes wrong in a worker under `/faulty/`, once the page has asked for it by a message: the storage is
 * full, or the engine ends. Browsers do either only after gigabytes.
 */
const FAULTS = `
const { clear, put } = IDBObjectStore.prototype;
const { Instance } = WebAssembly;
let fault = "";
let rewritePuts = 0;
const orders = new BroadcastChannel("faults");
orders.onmessage = ({ data }) => { fault = data; rewritePuts = 0; orders.postMessage("ready"); };
IDBObjectStore.prototype.clear = function (...given) {
  if (fault === "rewrite_chunk2") rewritePuts = 1;
  return clear.apply(this, given);
};
IDBObjectStore.prototype.put = function (...given) {
  if (typeof given[1] === "number") {
    if (fault === "full") {
      throw new DOMException("no room", "QuotaExceededError");
    }
    if (fault === "rewrite_chunk2" && rewritePuts > 0) {
      if (rewritePuts === 2) {
        fault = "";
        rewritePuts = 0;
        throw new DOMException("no room", "QuotaExceededError");
      }
      rewritePuts += 1;
    }
  }
  return put.apply(this, given);
};
WebAssembly.Instance = function (module) {
  const { exports } = new Instance(module);
  const stops = (what) => (...given) => {
    if (fault === what) {
      fault = "";
      throw new WebAssembly.RuntimeError("unreachable");
    }
    return exports[what](...given);
  };
  return { exports: { ...exports, run: stops("run"), search_ids: stops("search_ids") } };
};
`;

/** `files` are more that a page can load, by their path. */
export function serve(files: Record<string, string | Uint8Array<ArrayBuffer> | undefined>): {
  url: string;
  stop(): void;
} {
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(request) {
      const { pathname } = new URL(request.url);
      if (pathname.endsWith("/")) {
        const headers = { ...HEADERS, "content-type": "text/html" };
        return new Response("<!doctype html><title>Test</title>", { headers });
      }
      const more = files[pathname];
      if (more !== undefined) {
        const type = pathname.endsWith(".js")
          ? "text/javascript"
          : typeof more === "string"
            ? "application/json"
            : "application/octet-stream";
        return new Response(more, { headers: { ...HEADERS, "content-type": type } });
      }
      const [, folder, subdir] = /^\/(\w+)\/(browser\/|)[\w.-]+$/.exec(pathname) ?? [];
      const name = path.basename(pathname);
      if (folder === "hashed" && !subdir) {
        const mapped: Record<string, string> = {
          "worker-abc123.js": "browser/browser-worker.js",
          "kept-docs.js": "browser/kept-docs.js",
          "wasm-engine.js": "browser/wasm-engine.js",
          "engine-d4e5f6.wasm": "talonsearch-en.wasm",
          "engine-full-f7e8d9.wasm": "talonsearch.wasm",
        };
        const target = mapped[name];
        const hashedFile = target ? Bun.file(path.join(DIST, target)) : undefined;
        if (!hashedFile || !(await hashedFile.exists())) {
          return new Response("not found", { status: 404, headers: HEADERS });
        }
        return new Response(hashedFile, { headers: HEADERS });
      }
      const file = Bun.file(path.join(DIST, subdir || "", name));
      const isMissing =
        (folder === "worker404" && name === "browser-worker.js") ||
        (folder === "wasm404" && name.endsWith(".wasm")) ||
        (folder === "fullonly" && name === "talonsearch-en.wasm");
      if (!folder || isMissing || !(await file.exists())) {
        return new Response("not found", { status: 404, headers: HEADERS });
      }
      if (folder === "faulty" && name === "browser-worker.js") {
        const headers = { ...HEADERS, "content-type": "text/javascript" };
        return new Response(FAULTS + (await file.text()), { headers });
      }
      if (folder === "untyped" && name.endsWith(".wasm")) {
        const headers = { ...HEADERS, "content-type": "application/octet-stream" };
        return new Response(file, { headers });
      }
      return new Response(file, { headers: HEADERS });
    },
  });
  return { url: `http://127.0.0.1:${server.port}`, stop: () => void server.stop(true) };
}

const kinds: Record<string, BrowserType | undefined> = { chromium, firefox, webkit };
/** `BROWSERS=firefox` runs the tests in that one only. */
export const wanted = (process.env["BROWSERS"] ?? Object.keys(kinds).join()).split(",");

export function launch(name: string): Promise<Browser> {
  const kind = kinds[name];
  if (!kind) {
    throw new Error(`BROWSERS names an unknown browser: ${name}`);
  }
  return kind.launch();
}
