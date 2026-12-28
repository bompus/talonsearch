#!/usr/bin/env bun
/**
 * Makes the files of the live example: `bun docs/live/build.ts <folder>`. It needs
 * `rustup target add wasm32-unknown-unknown`.
 *
 * - `talonsearch.wasm`, `live-search.js` and `live-search.css`: what a page needs
 * - `live-search.html`: the example to put in a page. Its answer is what the engine just gave.
 * - `live-example.html` and `around.css`: a page with only that
 */
import { cpSync, mkdirSync } from "node:fs";
import { join, resolve } from "node:path";
import { Engine } from "./engine.ts";
import { products } from "./example.ts";
import { toHtml } from "./tree.ts";
import { ask, still } from "./view.ts";

if (!process.argv[2]) {
  console.error("usage: bun docs/live/build.ts <folder>");
  process.exit(2);
}
const out = resolve(process.argv[2]);
const here = import.meta.dir;
const root = join(here, "../..");
const target = "wasm32-unknown-unknown";
await Bun.$`cargo build --locked -p talonsearch-wasm --target ${target} --profile wasm`.cwd(root);

mkdirSync(out, { recursive: true });
const wasm = await Bun.file(join(root, "target", target, "wasm/talonsearch_wasm.wasm")).bytes();
const engine = new Engine(new WebAssembly.Module(wasm));
engine.open(products.schema, products.docs);
const answer = ask(
  engine,
  products.search,
  JSON.parse(products.schema),
  JSON.parse(products.docs).length,
);
const example = toHtml([
  "live-search",
  {
    class: "demo not-content",
    engine: "talonsearch.wasm",
    search: JSON.stringify(products.search),
    typo: products.typo,
  },
  ...still(products, answer),
]);
const page = await Bun.file(join(here, "live-example.html")).text();
await Bun.write(join(out, "talonsearch.wasm"), wasm);
await Bun.write(join(out, "live-search.html"), `${example}\n`);
await Bun.write(
  join(out, "live-example.html"),
  page.replace("<!--EXAMPLE-->", () => example),
);
await Bun.build({
  entrypoints: [join(here, "live-search.ts")],
  target: "browser",
  minify: true,
  outdir: out,
});
for (const css of ["live-search.css", "around.css"]) {
  cpSync(join(here, css), join(out, css));
}
console.log(`${out}: ${wasm.length} bytes of WebAssembly`);
