// The JavaScript of a package module, made from its TypeScript by Node alone, so that no package can
// change what a release ships. The types become spaces and the rest stays as written; Node throws on
// syntax that needs more than that, such as an enum. `from "./x.ts"` becomes `from "./x.js"`.
// packages/talonsearch/test/take-built.test.ts compares the result with that of tsc.
import { stripTypeScriptTypes } from "node:module";

export function toJavaScript(typescript: string): string {
  return stripTypeScriptTypes(typescript).replace(/ from "(\.\/[\w/-]+)\.ts"/g, ' from "$1.js"');
}
