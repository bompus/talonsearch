import { afterEach, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import pkg from "../package.json";

const ROOT = path.resolve(import.meta.dir, "../../..");
const SCRIPT = path.join(ROOT, "scripts/take-built.ts");
const MODULES = fs
  .readdirSync(path.resolve(import.meta.dir, "../src"), { recursive: true, encoding: "utf8" })
  .filter((file) => file.endsWith(".ts"))
  .map((file) => file.replaceAll("\\", "/").replace(/\.ts$/, ""));
const PLATFORMS = {
  "darwin-arm64": "libtalonsearch_ffi.dylib",
  "darwin-x64": "libtalonsearch_ffi.dylib",
  "linux-arm64": "libtalonsearch_ffi.so",
  "linux-x64": "libtalonsearch_ffi.so",
  "win32-x64": "talonsearch_ffi.dll",
};
const WHEELS = [
  "any",
  "macosx_10_12_x86_64",
  "macosx_11_0_arm64",
  "manylinux_2_34_aarch64",
  "manylinux_2_34_x86_64",
  "win_amd64",
].map((platform) => `talonsearch-${pkg.version}-py3-none-${platform}.whl`);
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
    add(`npm-types/${name}.d.ts`);
  }
  add("npm-wasm/talonsearch.wasm");
  add("npm-wasm/talonsearch-en.wasm");
  add("npm-wasm/talonsearch-bundle.wasm");
  add("npm-wasm/talonsearch-bundle-en.wasm");
  add(`release-android/talonsearch-android-v${pkg.version}.aar`);
  for (const [platform, library] of Object.entries(PLATFORMS)) {
    add(`npm-${platform}/${library}`);
    add(`release-${platform}/talonsearch-v${pkg.version}-${platform}.tar.gz`);
  }
  for (const wheel of WHEELS) {
    add(`release-python/${wheel}`);
  }
  // Also what the script must not take, so that only the names keep that out.
  const digests = (): string => {
    const files = [...new Bun.Glob("**/*").scanSync(path.join(dir, "built"))];
    const lines = files.map((file) => {
      const name = file.replaceAll("\\", "/");
      const text = fs.readFileSync(path.join(dir, "built", file));
      return `${new Bun.CryptoHasher("sha256").update(text).digest("hex")}  ${name}`;
    });
    // As toJSON writes the outputs of a job.
    return JSON.stringify({ a: lines.slice(0, 9).join(" "), b: lines.slice(9).join(" ") }, null, 2);
  };
  return {
    dir,
    add,
    digests,
    run: (what: string, sha256s: string | Record<string, string> = digests()) => {
      // The release has no Bun in the jobs that run this.
      const env: Record<string, string | undefined> = { ...process.env };
      delete env["SHA256S"];
      for (const k of Object.keys(env)) {
        if (k.startsWith("SHA256S_")) {
          delete env[k];
        }
      }
      if (typeof sha256s === "string") {
        env["SHA256S"] = sha256s;
      } else {
        Object.assign(env, sha256s);
      }
      const r = spawnSync("node", [SCRIPT, what, "built", "out"], {
        cwd: dir,
        encoding: "utf8",
        env,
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
  for (const name of ["npm-types", "npm-linux-x64"]) {
    add(`${name}/.npmrc`, "registry=https://example.com/");
    add(`${name}/.git/HEAD`, "ref: /proc/self/environ");
    add(`${name}/package.json`, `{"publishConfig":{"registry":"https://example.com/"}}`);
    add(`${name}/README.md`, "not ours");
    add(`${name}/http.js`, "not ours");
  }
  const { code, files } = run("npm");
  expect(code).toBe(0);
  const native = Object.entries(PLATFORMS).flatMap(([platform, library]) =>
    ["LICENSE", "LICENSE-third-party.txt", "README.md", library, "package.json"].map(
      (f) => `@bompus/talonsearch-${platform}/${f}`,
    ),
  );
  const js = MODULES.flatMap((name) => [`dist/${name}.d.ts`, `dist/${name}.js`]);
  const main = [
    "LICENSE",
    "LICENSE-third-party.txt",
    "README.md",
    "package.json",
    "dist/talonsearch.wasm",
    "dist/talonsearch-en.wasm",
    "dist/talonsearch-bundle.wasm",
    "dist/talonsearch-bundle-en.wasm",
    ...js,
  ].map((f) => `talonsearch/${f}`);
  const notices = [
    "linux-x64/LICENSE-bun-zstd",
    "linux-x64/LICENSE-bun-malloc",
    "linux-arm64/LICENSE-bun-malloc",
  ].map((f) => `@bompus/talonsearch-${f}`);
  expect(files).toEqual([...native, ...notices, ...main].toSorted());

  const read = (file: string): string => fs.readFileSync(path.join(dir, "out", file), "utf8");
  expect(JSON.parse(read("talonsearch/package.json"))).toEqual(pkg);
  expect(read("talonsearch/dist/http.d.ts")).toBe("http.d.ts");
  expect(read("talonsearch/dist/http.js")).toContain("class TalonHttpClient");
  expect(JSON.parse(read("@bompus/talonsearch-win32-x64/package.json"))).toMatchObject({
    name: "@bompus/talonsearch-win32-x64",
    version: pkg.version,
    os: ["win32"],
    cpu: ["x64"],
    files: ["talonsearch_ffi.dll", "LICENSE", "README.md", "LICENSE-third-party.txt"],
  });
  expect(read("@bompus/talonsearch-linux-x64/README.md")).toContain(
    "Precompiled native FFI binary",
  );
});

test("makes the JavaScript that tsc makes, and it loads in Node and Bun", () => {
  const { dir, run } = setup();
  expect(run("npm").code).toBe(0);
  const tsc = spawnSync(process.execPath, ["run", "build:pkg", "--outDir", path.join(dir, "tsc")], {
    cwd: ROOT,
    encoding: "utf8",
  });
  expect(tsc.status, tsc.stdout + tsc.stderr).toBe(0);

  // Printed again without comments and spacing, which is all that may differ. The parser takes no
  // TypeScript.
  const js = new Bun.Transpiler({ loader: "js", minifyWhitespace: true });
  const code = (file: string): string =>
    js.transformSync(fs.readFileSync(path.join(dir, file), "utf8"));
  for (const name of MODULES) {
    const made = code(`out/talonsearch/dist/${name}.js`);
    expect(made).toBe(code(`tsc/${name}.js`));
    expect(made).not.toMatch(/from ?"[^"]*\.ts"/);
  }

  fs.mkdirSync(path.join(dir, "node_modules"));
  fs.renameSync(path.join(dir, "out/talonsearch"), path.join(dir, "node_modules/talonsearch"));
  fs.writeFileSync(path.join(dir, "tsc/package.json"), `{"type":"module"}`);
  fs.writeFileSync(
    path.join(dir, "load.mjs"),
    `const [entry, file] = process.argv.slice(2);
const names = async (from) => Object.keys(await import(from)).join();
console.log(await names(entry), await names(file));`,
  );
  for (const runtime of ["node", process.execPath]) {
    const bun = runtime !== "node";
    for (const [entry, target] of Object.entries(pkg.exports)) {
      // `bun:ffi` is only in Bun.
      if (entry === "./native/bun" && !bun) {
        continue;
      }
      const file = bun && "bun" in target ? target.bun.default : target.default;
      const r = spawnSync(
        runtime,
        ["load.mjs", path.posix.join("talonsearch", entry), file.replace("./dist", "./tsc")],
        { cwd: dir, encoding: "utf8" },
      );
      expect(r.status, r.stderr).toBe(0);
      const [made, expected] = r.stdout.trim().split(" ");
      expect(made).toContain("Talon");
      expect(made).toBe(expected);
    }
  }
});

test("takes the release files by name", () => {
  const { add, run } = setup();
  add("release-linux-x64/--repo=example.tar.gz");
  const { code, files } = run("release");
  expect(code).toBe(0);
  expect(files).toEqual(
    [
      ...WHEELS,
      `talonsearch-android-v${pkg.version}.aar`,
      ...Object.keys(PLATFORMS).map((p) => `talonsearch-v${pkg.version}-${p}.tar.gz`),
    ].toSorted(),
  );
});

test("takes the wheels by name", () => {
  const { add, run } = setup();
  add("release-python/other-1.0-py3-none-any.whl");
  expect(run("wheels")).toMatchObject({ code: 0, files: WHEELS });
});

test("takes the libraries for the wheels, and the Linux archives for the image", () => {
  const { dir, run } = setup();
  expect(run("libraries")).toMatchObject({
    code: 0,
    files: Object.entries(PLATFORMS).map(([platform, library]) => `npm-${platform}/${library}`),
  });
  fs.rmSync(path.join(dir, "out"), { recursive: true });
  expect(run("image")).toMatchObject({
    code: 0,
    files: ["arm64", "x64"].map((cpu) => `talonsearch-v${pkg.version}-linux-${cpu}.tar.gz`),
  });
});

test("refuses a file that is not the one its job made", () => {
  for (const [what, file] of [
    ["npm", "npm-types/index.d.ts"],
    ["npm", "npm-types/browser/browser-worker.d.ts"],
    ["npm", "npm-win32-x64/talonsearch_ffi.dll"],
    ["npm", "npm-wasm/talonsearch.wasm"],
    ["npm", "npm-wasm/talonsearch-en.wasm"],
    ["libraries", "npm-win32-x64/talonsearch_ffi.dll"],
    ["image", `release-linux-arm64/talonsearch-v${pkg.version}-linux-arm64.tar.gz`],
    ["wheels", `release-python/${WHEELS[0]}`],
    ["release", `release-android/talonsearch-android-v${pkg.version}.aar`],
    ["release", `release-darwin-x64/talonsearch-v${pkg.version}-darwin-x64.tar.gz`],
  ] as const) {
    const { dir, add, digests, run } = setup();
    const made = digests();
    add(file, "of another job");
    const refused = { code: 1, err: expect.stringContaining("not the file that its job made") };
    expect(run(what, made)).toMatchObject(refused);
    fs.rmSync(path.join(dir, "out"), { recursive: true });
    expect(run(what, made.replace(file, "other/name"))).toMatchObject(refused);
    fs.rmSync(path.join(dir, "out"), { recursive: true });
    // An output of another job that names the file too.
    expect(run(what, { SHA256S_A: made, SHA256S_B: digests() })).toMatchObject({
      code: 1,
      err: expect.stringContaining("two digests"),
    });
    fs.rmSync(path.join(dir, "out"), { recursive: true, force: true });
    // A dangling 64-hex token in one source must fail rather than shifting into the next source.
    expect(run(what, { SHA256S_A: `${"a".repeat(64)}`, SHA256S_B: made })).toMatchObject({
      code: 1,
      err: expect.stringContaining("unpaired token"),
    });
  }
});

test("Bun finds the library of the installed package from any folder", () => {
  const { dir, run } = setup();
  expect(run("npm").code).toBe(0);
  fs.renameSync(path.join(dir, "out"), path.join(dir, "node_modules"));
  const dist = path.join(dir, "node_modules/talonsearch/dist/native-bun.js");
  const platform = `${process.platform}-${process.arch}`;
  const elsewhere = path.join(dir, "elsewhere");
  fs.mkdirSync(elsewhere);
  const r = spawnSync(
    process.execPath,
    ["-p", `(await import(${JSON.stringify(dist)})).resolveNativeLibraryPath()`],
    { cwd: elsewhere, encoding: "utf8", env: { ...process.env, TALONSEARCH_LIB_PATH: "" } },
  );
  expect(r.stdout.trim(), r.stderr).toContain(
    path.join("node_modules", "@bompus", `talonsearch-${platform}`),
  );
});

test.skipIf(process.platform === "win32")("refuses a link and a missing file", () => {
  for (const [what, file] of [
    ["npm", "npm-types/index.d.ts"],
    ["npm", "npm-types/browser"],
    ["npm", "npm-wasm"],
    ["npm", "npm-wasm/talonsearch.wasm"],
    ["npm", "npm-wasm/talonsearch-en.wasm"],
    ["npm", "npm-linux-x64/libtalonsearch_ffi.so"],
    ["npm", "npm-linux-x64"],
    ["npm", ""],
    ["wheels", `release-python/${WHEELS[0]}`],
    ["release", `release-android/talonsearch-android-v${pkg.version}.aar`],
    ["release", `release-python/${WHEELS[0]}`],
  ] as const) {
    const { dir, digests, run } = setup();
    const made = digests();
    const at = path.join(dir, "built", file);
    fs.renameSync(at, path.join(dir, "elsewhere"));
    expect(run(what, made)).toMatchObject({ code: 1, err: expect.stringContaining("ENOENT") });
    fs.rmSync(path.join(dir, "out"), { recursive: true });
    fs.symlinkSync(path.join(dir, "elsewhere"), at);
    expect(run(what, made)).toMatchObject({
      code: 1,
      err: expect.stringContaining("not a plain file"),
    });
  }
});

test("finds the wheels of a release candidate, which Python names differently", () => {
  const { dir, add, digests } = setup();
  const checkout = path.join(dir, "checkout");
  for (const file of ["scripts/take-built.ts", "scripts/build-js.ts"]) {
    fs.mkdirSync(path.join(checkout, "scripts"), { recursive: true });
    fs.copyFileSync(path.join(ROOT, file), path.join(checkout, file));
  }
  const manifest = path.join(checkout, "packages/talonsearch/package.json");
  fs.mkdirSync(path.dirname(manifest), { recursive: true });
  fs.writeFileSync(manifest, JSON.stringify({ ...pkg, version: "1.0.0-rc.1" }));
  const wheels = WHEELS.map((wheel) => wheel.replace(pkg.version, "1.0.0rc1"));
  for (const wheel of wheels) {
    add(`release-python/${wheel}`);
  }
  const r = spawnSync(
    "node",
    [path.join(checkout, "scripts/take-built.ts"), "wheels", "built", "out"],
    {
      cwd: dir,
      encoding: "utf8",
      env: { ...process.env, SHA256S: digests() },
    },
  );
  expect(r.stderr).toBe("");
  expect(fs.readdirSync(path.join(dir, "out")).toSorted()).toEqual(wheels.toSorted());
});
