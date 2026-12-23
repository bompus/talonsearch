import { afterEach, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import pkg from "../package.json";

const SCRIPT = path.resolve(import.meta.dir, "../../../scripts/take-built.ts");
const MODULES = fs
  .readdirSync(path.resolve(import.meta.dir, "../src"))
  .map((file) => file.replace(/\.ts$/, ""));
const PLATFORMS = {
  "darwin-arm64": "libtalonsearch_ffi.dylib",
  "darwin-x64": "libtalonsearch_ffi.dylib",
  "linux-arm64": "libtalonsearch_ffi.so",
  "linux-x64": "libtalonsearch_ffi.so",
  "win32-x64": "talonsearch_ffi.dll",
};
const dirs: string[] = [];

afterEach(() => {
  for (const d of dirs.splice(0)) {
    fs.rmSync(d, { recursive: true, force: true });
  }
});

/** What the build jobs upload, each file with its own name as content. */
function setup() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_publish_"));
  dirs.push(dir);
  const add = (file: string, text = path.basename(file)): void => {
    const to = path.join(dir, "built", file);
    fs.mkdirSync(path.dirname(to), { recursive: true });
    fs.writeFileSync(to, text);
  };
  for (const name of MODULES) {
    add(`npm-js/${name}.js`);
    add(`npm-js/${name}.d.ts`);
  }
  for (const [platform, library] of Object.entries(PLATFORMS)) {
    add(`npm-${platform}/${library}`);
    add(`release-${platform}/talonsearch-v${pkg.version}-${platform}.tar.gz`);
  }
  add(`release-python/talonsearch-${pkg.version}-py3-none-any.whl`);
  return {
    dir,
    add,
    run: (what: string) => {
      // The release has no Bun in the jobs that run this.
      const r = spawnSync("node", [SCRIPT, what, "built", "out"], {
        cwd: dir,
        encoding: "utf8",
      });
      const out = path.join(dir, "out");
      const files = fs.existsSync(out)
        ? fs
            .readdirSync(out, { recursive: true, withFileTypes: true })
            .filter((e) => !e.isDirectory())
            .map((e) => path.relative(out, path.join(e.parentPath, e.name)).replaceAll("\\", "/"))
        : [];
      return { code: r.status, err: r.stderr, files: files.toSorted() };
    },
  };
}

test("makes the npm packages from the checkout and the named files only", () => {
  const { dir, add, run } = setup();
  // Each of these would change what npm publishes, or where to.
  for (const name of ["npm-js", "npm-linux-x64"]) {
    add(`${name}/.npmrc`, "registry=https://example.com/");
    add(`${name}/.git/HEAD`, "ref: /proc/self/environ");
    add(`${name}/package.json`, `{"publishConfig":{"registry":"https://example.com/"}}`);
    add(`${name}/README.md`, "not ours");
  }
  const { code, files } = run("npm");
  expect(code).toBe(0);
  const native = Object.entries(PLATFORMS).flatMap(([platform, library]) =>
    ["LICENSE", "README.md", library, "package.json"].map((f) => `@talonsearch/${platform}/${f}`),
  );
  const js = MODULES.flatMap((name) => [`dist/${name}.d.ts`, `dist/${name}.js`]);
  const main = ["LICENSE", "README.md", "package.json", ...js].map((f) => `talonsearch/${f}`);
  expect(files).toEqual([...native, ...main].toSorted());

  const read = (file: string): string => fs.readFileSync(path.join(dir, "out", file), "utf8");
  expect(JSON.parse(read("talonsearch/package.json"))).toEqual(pkg);
  expect(read("talonsearch/dist/http.js")).toBe("http.js");
  expect(JSON.parse(read("@talonsearch/win32-x64/package.json"))).toMatchObject({
    name: "@talonsearch/win32-x64",
    version: pkg.version,
    os: ["win32"],
    cpu: ["x64"],
    files: ["talonsearch_ffi.dll", "LICENSE", "README.md"],
  });
  expect(read("@talonsearch/linux-x64/README.md")).toContain("Precompiled native FFI binary");
});

test("takes the release files by name", () => {
  const { add, run } = setup();
  add("release-linux-x64/--repo=example.tar.gz");
  const { code, files } = run("release");
  expect(code).toBe(0);
  expect(files).toEqual([
    `talonsearch-${pkg.version}-py3-none-any.whl`,
    ...Object.keys(PLATFORMS).map((p) => `talonsearch-v${pkg.version}-${p}.tar.gz`),
  ]);
});

test.skipIf(process.platform === "win32")("refuses a link and a missing file", () => {
  for (const [what, file] of [
    ["npm", "npm-js/index.d.ts"],
    ["npm", "npm-linux-x64/libtalonsearch_ffi.so"],
    ["npm", "npm-linux-x64"],
    ["npm", ""],
    ["release", `release-python/talonsearch-${pkg.version}-py3-none-any.whl`],
  ] as const) {
    const { dir, run } = setup();
    const at = path.join(dir, "built", file);
    fs.renameSync(at, path.join(dir, "elsewhere"));
    expect(run(what)).toMatchObject({ code: 1, err: expect.stringContaining("ENOENT") });
    fs.rmSync(path.join(dir, "out"), { recursive: true });
    fs.symlinkSync(path.join(dir, "elsewhere"), at);
    expect(run(what)).toMatchObject({ code: 1, err: expect.stringContaining("not a plain file") });
  }
});
