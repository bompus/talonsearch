// Flags associative-array keys that `shfmt -w` would change. shfmt parses an unquoted
// subscript as arithmetic, so `declare -A M=([a-b]=x)`, `M[a-b]=x` and `${M[a-b]}` come
// out as `a - b`, and bash then stores or reads the key `a - b` (guidance/code-quality-tooling.md).
// A key passes when it is quoted (`["a-b"]`) or holds no binary arithmetic operator (- + * / % ** << == += ...)
// outside quotes and `${...}` expansions, and no unary operator (`-1`, `-a`, `!a`); a bare `N[a-b]` inside a key
// counts too, since it is key text.
// Only arrays declared with -A in the same file are checked, by name for the whole file, so a
// `local -a M` that shadows an associative `M` is flagged too: quote its key. Indexed arrays keep arithmetic subscripts.
// A computed declared name (`declare -A "M$v"`) is not known before the script runs, so it declares nothing here.
// The script is read with shfmt's own parser (`shfmt --tojson`), so what counts as a key is what shfmt will
// rewrite: a literal `MAP[a-b]` in a string, comment or quoted heredoc is text, not a key, and a quoted ")" or
// a here-string cannot confuse it. A file shfmt cannot parse is an error (exit 2), not a pass.
// Usage: bun scripts/check-shell-keys.ts <file...>  Exit 1 when any key is flagged, 2 when a file cannot be parsed.
import { readFileSync } from "node:fs";

type Node = { [key: string]: unknown };
const isNode = (v: unknown): v is Node => typeof v === "object" && v !== null && !Array.isArray(v);
const offsetOf = (pos: unknown): number =>
  isNode(pos) && typeof pos.Offset === "number" ? pos.Offset : 0;
const lineOf = (pos: unknown): number =>
  isNode(pos) && typeof pos.Line === "number" ? pos.Line : 0;

/** True when shfmt rewrites this key text inside a subscript (`M[(a,b)]=x` becomes `M[(a, b)]=x`). */
function rewritten(key: string): boolean {
  const line = `M[${key}]=x`;
  const r = Bun.spawnSync(["shfmt"], {
    stdin: new TextEncoder().encode(`${line}\n`),
    stdout: "pipe",
    stderr: "pipe",
  });
  return r.exitCode === 0 && r.stdout.toString().trim() !== line;
}

/**
 * True when shfmt would rewrite the subscript: any binary operator but the comma gets spaces, as does a `name[..]`
 * in key text. A comma or a unary operator (`!a` becomes `! a`, `- a` becomes `-a`) is only sometimes rewritten,
 * so those nodes ask shfmt about their own text. `at` gives the source text of a node.
 */
function arithmetic(index: unknown, at: (node: Node) => string): boolean {
  if (!isNode(index)) {
    return false;
  }
  if (index.Type === "BinaryArithm" && index.Op !== ",") {
    return true;
  }
  if (index.Type === "UnaryArithm") {
    // Every unquoted unary key is flagged, a signed number too: shfmt rewrites some (`!a` becomes `! a`,
    // `- 1` and `- a` lose the space), and an already formatted `-1` or `-a` may be what it made of one.
    return true;
  }
  if (index.Type === "BinaryArithm") {
    return rewritten(at(index)) || arithmetic(index.X, at) || arithmetic(index.Y, at);
  }
  if (index.Type === "ParenArithm") {
    return rewritten(at(index)) || arithmetic(index.X, at);
  }
  if (index.Type === "Word" && Array.isArray(index.Parts)) {
    return index.Parts.some(
      (p) => isNode(p) && p.Type === "ParamExp" && p.Short === true && arithmetic(p.Index, at),
    );
  }
  return false;
}

/** The text of a word made of literals and quotes, with "?" for anything computed. */
function literal(word: unknown): string {
  if (!isNode(word) || !Array.isArray(word.Parts)) {
    return "";
  }
  return word.Parts.map((p) => {
    if (!isNode(p)) {
      return "?";
    }
    if (p.Type === "DblQuoted") {
      return literal(p);
    }
    return typeof p.Value === "string" ? p.Value : "?";
  }).join("");
}

const DECLARATIONS = new Set(["declare", "local", "typeset", "readonly"]);
const isAssocFlag = (f: string) => /^-[A-Za-z]*A[A-Za-z]*$/.test(f);
/** A variable name from a declaration word: `M`, `'M'`, `M=v` or `M[key]=v` (the element and assignment parts are dropped). */
const declaredName = (word: string): string | undefined =>
  /^([A-Za-z_][A-Za-z0-9_]*)(?:\[[\s\S]*\])?(?:\+?=[\s\S]*)?$/.exec(word)?.[1];
/**
 * A print flag (`-p`, also `-pA`): `declare -p M` and `readonly -pA M` only print a bare name, while an operand
 * that assigns (`M=`, `M=(...)`, `M+=x`) is still declared. Bash applies this per operand: in
 * `readonly -pA N=() M`, N becomes associative and M keeps its own type.
 */
const hasPrintFlag = (words: string[]) => words.some((w) => /^-[A-Za-z]*p[A-Za-z]*$/.test(w));
/** Options of `command` that run the builtin (`-p`); `-v` and `-V` only describe it. */
const COMMAND_RUN_OPTIONS = new Set(["-p", "--"]);

/** Names declared as associative arrays (`declare -A`, `local -A`, `typeset -A`, `readonly -A`, `-gA`, also behind `command [-p]` or `builtin`); `declare -p` creates nothing. */
export function assocNames(tree: unknown): Set<string> {
  const names = new Set<string>();
  const addFrom = (words: string[]) => {
    if (words.some((w) => w.startsWith("-") && isAssocFlag(w))) {
      const print = hasPrintFlag(words);
      for (const w of words) {
        const name = w.startsWith("-") || (print && !w.includes("=")) ? undefined : declaredName(w);
        if (name !== undefined) {
          names.add(name);
        }
      }
    }
  };
  const walk = (n: unknown): void => {
    if (Array.isArray(n)) {
      n.forEach(walk);
    } else if (isNode(n)) {
      if (n.Type === "DeclClause" && Array.isArray(n.Args)) {
        addFrom(
          n.Args.flatMap((a) => {
            if (!isNode(a)) {
              return [];
            }
            // An operand that assigns (`M=v`, `M=(...)`) keeps its `=`, so a print flag beside it still declares.
            // shfmt marks a bare name `Naked`; `M=`, `M=(...)` and `M+=x` carry a Name without it.
            const assigns = isNode(a.Name) && a.Naked !== true;
            return [
              isNode(a.Name) && typeof a.Name.Value === "string"
                ? `${a.Name.Value}${assigns ? "=" : ""}`
                : literal(a.Value),
            ];
          }),
        );
      } else if (n.Type === "CallExpr" && Array.isArray(n.Args)) {
        // `command declare -A M` and `FOO=1 declare -A M` are command calls, not declaration clauses.
        const words = n.Args.map((a) => literal(a));
        let at = 0;
        while (words[at] === "command" || words[at] === "builtin") {
          at++;
          while (COMMAND_RUN_OPTIONS.has(words[at] ?? "")) {
            at++;
          }
        }
        if (DECLARATIONS.has(words[at] ?? "")) {
          addFrom(words.slice(at + 1));
        }
      }
      Object.values(n).forEach(walk);
    }
  };
  walk(tree);
  return names;
}

export interface Hit {
  line: number;
  key: string;
}

/** The syntax tree of a shell script from shfmt, or an error naming what shfmt said. */
function parse(source: string, filename?: string): unknown {
  const r = Bun.spawnSync(
    ["shfmt", ...(filename === undefined ? [] : ["--filename", filename]), "--tojson"],
    {
      stdin: new TextEncoder().encode(source),
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  if (r.exitCode !== 0) {
    throw new Error(`shfmt could not parse the script: ${r.stderr.toString().trim()}`);
  }
  return JSON.parse(r.stdout.toString());
}

/**
 * The key bash stores for the subscript whose expression starts at `from`: the text between that
 * subscript's own brackets, blanks kept and line continuations removed. shfmt's node starts at the
 * expression and can end before a nested `]`, so walk back over blanks and continuations to its `[`,
 * then forward to the `]` that closes it, counting nested brackets.
 */
export function subscriptText(bytes: Uint8Array, from: number): string | undefined {
  let open = from - 1;
  while (open >= 0 && bytes[open] !== 0x5b) {
    const continuation = bytes[open] === 0x0a && bytes[open - 1] === 0x5c;
    if (!continuation && ![0x20, 0x09, 0x0a].includes(bytes[open] ?? 0)) {
      return undefined;
    }
    open -= continuation ? 2 : 1;
  }
  if (open < 0) {
    return undefined;
  }
  // The reported text is best effort for unusual shell in a key; which keys are flagged does not depend on it.
  // Walk from the subscript's "[" with the shell's quoting and expansions, so a bracket inside quotes, `$(...)`,
  // `${...}` or backquotes is part of the key, and keep the text bash keeps: a line continuation is removed
  // except inside single or ANSI-C ($'...') quotes.
  const stack: string[] = [];
  const kept: number[] = [];
  let depth = 0;
  for (let i = open + 1; i < bytes.length; i++) {
    const b = bytes[i] ?? 0;
    const next = bytes[i + 1];
    const top = stack.at(-1);
    if (top === "'") {
      // Inside backquotes bash removes a continuation before it reads the inner quotes.
      if (b === 0x5c && next === 0x0a && stack.includes("`")) {
        i++;
        continue;
      }
      if (b === 0x27) {
        stack.pop();
      }
      kept.push(b);
      continue;
    }
    if (b === 0x5c) {
      if (next === 0x0a && top !== "$'") {
        i++;
        continue;
      }
      kept.push(b);
      if (next !== undefined) {
        kept.push(next);
        i++;
      }
      continue;
    }
    kept.push(b);
    if (top === "$'") {
      if (b === 0x27) {
        stack.pop();
      }
    } else if (b === 0x24 && next === 0x24) {
      // `$$` is the process ID, so its second dollar never opens `$'...'` or an expansion.
      kept.push(next);
      i++;
    } else if (b === 0x24 && (next === 0x28 || next === 0x7b || (next === 0x27 && top !== '"'))) {
      stack.push(next === 0x28 ? "(" : next === 0x7b ? "{" : "$'");
      kept.push(next);
      i++;
    } else if (b === 0x60) {
      if (top === "`") {
        stack.pop();
      } else {
        stack.push("`");
      }
    } else if (top === '"') {
      if (b === 0x22) {
        stack.pop();
      }
    } else if (b === 0x22 || b === 0x27) {
      stack.push(b === 0x22 ? '"' : "'");
    } else if (top === "(") {
      if (b === 0x28) {
        stack.push("(");
      } else if (b === 0x29) {
        stack.pop();
      }
    } else if (top === "{") {
      if (b === 0x7d) {
        stack.pop();
      }
    } else if (top === undefined && b === 0x5b) {
      depth++;
    } else if (top === undefined && b === 0x5d && depth-- === 0) {
      kept.pop();
      return new TextDecoder().decode(new Uint8Array(kept));
    }
  }
  return undefined;
}

/** Each unquoted key holding an arithmetic operator, in element assignments, reads and `NAME=( ... )` lists. */
export function flaggedKeys(source: string, filename?: string): Hit[] {
  const tree = parse(source, filename);
  const assoc = assocNames(tree);
  const bytes = new TextEncoder().encode(source);
  const decoder = new TextDecoder();
  const text = (node: Node) => decoder.decode(bytes.slice(offsetOf(node.Pos), offsetOf(node.End)));
  const hits: (Hit & { at: number })[] = [];
  const check = (name: unknown, index: unknown) => {
    if (typeof name === "string" && assoc.has(name) && arithmetic(index, text) && isNode(index)) {
      const from = offsetOf(index.Pos);
      hits.push({
        at: from,
        line: lineOf(index.Pos),
        key: subscriptText(bytes, from) ?? decoder.decode(bytes.slice(from, offsetOf(index.End))),
      });
    }
  };
  const walk = (n: unknown): void => {
    if (Array.isArray(n)) {
      n.forEach(walk);
    } else if (isNode(n)) {
      if (n.Type === "ParamExp" && isNode(n.Param)) {
        check(n.Param.Value, n.Index);
      }
      if (isNode(n.Name) && typeof n.Name.Value === "string") {
        // `NAME[key]=v` and `NAME=([key]=v ...)`: elements of the array take the name from the assignment.
        check(n.Name.Value, n.Index);
        if (isNode(n.Array)) {
          for (const elem of Array.isArray(n.Array.Elems) ? n.Array.Elems : []) {
            if (isNode(elem)) {
              check(n.Name.Value, elem.Index);
            }
          }
        }
      }
      Object.values(n).forEach(walk);
    }
  };
  walk(tree);
  return hits.sort((a, b) => a.at - b.at).map(({ line, key }) => ({ line, key }));
}

if (import.meta.main) {
  let failed = false;
  let broken = false;
  for (const file of process.argv.slice(2)) {
    try {
      for (const hit of flaggedKeys(readFileSync(file, "utf8"), file)) {
        console.error(
          `${file}:${hit.line}: quote the associative-array key [${hit.key}]; shfmt reads it as arithmetic`,
        );
        failed = true;
      }
    } catch (error) {
      console.error(`${file}: ${error instanceof Error ? error.message : String(error)}`);
      broken = true;
    }
  }
  process.exit(broken ? 2 : failed ? 1 : 0);
}
