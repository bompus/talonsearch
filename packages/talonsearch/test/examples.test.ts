// Copies the examples of README.md, llms.txt and docs/first-search.md into an empty directory,
// type-checks the TypeScript and runs every block in order. A comment after `console.log(...);` or
// `print(...)` is what that line must print. A block with a file name after its language is written
// to that file.
import { afterAll, expect, test } from "bun:test";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { nativeLibFilename } from "../src/native-core.ts";

const ROOT = path.resolve(import.meta.dir, "../../..");
const RELEASE = path.join(ROOT, "target/release");
const CLI = path.join(RELEASE, process.platform === "win32" ? "talonsearch.exe" : "talonsearch");
const ENV = {
  ...process.env,
  TALONSEARCH_LIB_PATH: path.join(RELEASE, nativeLibFilename()),
  PYTHONPATH: path.join(ROOT, "packages/python/src"),
};
const ADDRESS = "127.0.0.1:7700";
const HAS_PYTHON = spawnSync("python3", ["--version"]).status === 0;

const cleanups: (() => void)[] = [];
afterAll(() => {
  for (const clean of cleanups.toReversed()) {
    clean();
  }
});

interface Block {
  lang: string;
  file: string | undefined;
  code: string;
}

function blocksOf(doc: string): Block[] {
  const text = fs.readFileSync(path.join(ROOT, doc), "utf8").replaceAll("\r\n", "\n");
  return [...text.matchAll(/^```(\w+)(?: (\S+))?\n([\s\S]*?)^```$/gm)].map((m) => ({
    lang: m[1] ?? "",
    file: m[2],
    code: m[3] ?? "",
  }));
}

function run(cmd: string, args: string[], cwd: string): string {
  const r = spawnSync(cmd, args, { cwd, env: ENV, encoding: "utf8", timeout: 30_000 });
  expect(r.status, `${cmd} ${args.join(" ")}\n${r.error ?? ""}${r.stdout}${r.stderr}`).toBe(0);
  return r.stdout;
}

/** An empty directory where `talonsearch` is installed as a package. */
function emptyProject(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_examples_"));
  cleanups.push(() => fs.rmSync(dir, { recursive: true, force: true }));
  const pkg = path.join(dir, "node_modules/talonsearch");
  fs.mkdirSync(pkg, { recursive: true });
  fs.copyFileSync(path.join(ROOT, "packages/talonsearch/package.json"), `${pkg}/package.json`);
  run(process.execPath, ["run", "build:pkg", "--outDir", path.join(pkg, "dist")], ROOT);
  fs.writeFileSync(path.join(dir, "package.json"), `{"type":"module"}`);
  return dir;
}

async function freeAddress(): Promise<string> {
  const server = net.createServer();
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as net.AddressInfo;
  await new Promise((resolve) => server.close(resolve));
  return `127.0.0.1:${port}`;
}

async function serve(cwd: string): Promise<void> {
  const server: ChildProcess = spawn(CLI, ["serve"], {
    cwd,
    env: ENV,
    stdio: ["ignore", "pipe", "inherit"],
  });
  cleanups.push(() => server.kill("SIGKILL"));
  await new Promise<void>((resolve, reject) => {
    server.stdout?.on("data", (c: Buffer) => String(c).includes("READY") && resolve());
    server.once("exit", (code) => reject(new Error(`talonsearch serve exited with ${code}`)));
  });
}

/** What the comments after the printing lines of an example promise. */
function promised(code: string): string[] {
  return [...code.matchAll(/^(?:console\.log\(.*\);  ?\/\/|\s*print\(.*\) {2}#) (.+)$/gm)]
    .map((m) => m[1] ?? "")
    .filter((text) => !text.startsWith("facets are"));
}

/** The address that the example with `curl` asks. */
function searchUrl(blocks: Block[]): string {
  return /^curl "(.+)"$/m.exec(blocks.map((b) => b.code).join("\n"))?.[1] ?? "";
}

function nodeMajor(): number {
  return Number.parseInt(run("node", ["-p", "process.versions.node"], ROOT), 10);
}

/** Runs the examples of `doc`, whose config is served with `rows` in it. */
async function runExamples(doc: string, runtime: string, rows?: [file: string, text: string]) {
  const dir = emptyProject();
  const address = await freeAddress();
  const blocks = blocksOf(doc).map((b) => ({ ...b, code: b.code.replaceAll(ADDRESS, address) }));
  for (const { file, code } of blocks) {
    if (file) {
      fs.writeFileSync(path.join(dir, file), code);
    }
  }
  const configFile = path.join(dir, "talonsearch.json");
  const config = JSON.parse(fs.readFileSync(configFile, "utf8")) as {
    http?: string;
    indexes: Record<string, { source?: unknown }>;
  };
  config.http = address;
  // No database here: the documents come from a file, as the text after the example says.
  delete config.indexes["products"]?.source;
  fs.writeFileSync(configFile, JSON.stringify(config));
  if (rows) {
    fs.writeFileSync(path.join(dir, rows[0]), rows[1]);
  }
  const text = fs.readFileSync(path.join(ROOT, doc), "utf8");
  const load = /talonsearch (import products products\.\w+)/.exec(text)?.[1];
  run(CLI, load?.split(" ") ?? [], dir);
  await serve(dir);

  const scripts = blocks
    .filter((b) => b.lang === "ts" || (b.lang === "python" && HAS_PYTHON))
    .map((b, i) => ({ ...b, name: `example-${i + 1}.${b.lang === "ts" ? "ts" : "py"}` }));
  for (const { name, code } of scripts) {
    fs.writeFileSync(path.join(dir, name), code);
  }
  const typescript = scripts.filter((s) => s.lang === "ts").map((s) => s.name);
  // Node.js 22 does not know `using`, so README.md says to compile the examples for it.
  const compile = runtime === "node" && nodeMajor() < 24;
  const output = compile ? "--target es2022 --lib esnext,dom" : "--noEmit --target esnext";
  const strict = `${output} --strict --module preserve`.split(" ");
  run(
    process.execPath,
    [path.join(ROOT, "node_modules/typescript/bin/tsc"), ...strict, ...typescript],
    dir,
  );
  for (const { lang, name, code } of scripts) {
    const file = compile ? name.replace(/ts$/, "js") : name;
    const printed = run(lang === "ts" ? runtime : "python3", [file], dir)
      .trim()
      .split("\n");
    for (const line of promised(code)) {
      expect(printed, name).toContain(line);
    }
  }
  return { blocks, scripts };
}

for (const runtime of ["bun", "node"]) {
  const bin = runtime === "bun" ? process.execPath : runtime;

  test(`the README examples run with ${runtime}`, async () => {
    const { blocks, scripts } = await runExamples("README.md", bin, [
      "products.csv",
      "id,name,summary,description,account_id,price\n1,Enamel mug,Camping mug,Holds 350 ml,7,9\n",
    ]);
    expect(scripts.map((s) => s.lang)).toEqual(HAS_PYTHON ? ["ts", "python", "ts"] : ["ts", "ts"]);
    expect(scripts.every((s) => promised(s.code).length > 0)).toBe(true);
    expect(await (await fetch(searchUrl(blocks))).json()).toMatchObject({ hits: [{ id: 1 }] });
  }, 60_000);

  test(`the llms.txt examples run with ${runtime}`, async () => {
    const { scripts } = await runExamples("llms.txt", bin);
    expect(scripts).toHaveLength(5);
  }, 60_000);

  test(`the examples of the first search run with ${runtime}`, async () => {
    const { blocks, scripts } = await runExamples("docs/first-search.md", bin);
    expect(scripts.map((s) => promised(s.code).length)).toEqual([1]);
    expect(await (await fetch(searchUrl(blocks))).json()).toMatchObject({ total_hits: 1 });
  }, 60_000);
}
