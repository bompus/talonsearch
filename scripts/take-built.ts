// Makes the folders that a release publishes: this checkout, the JavaScript made from it here, and
// the files that other jobs built.
// It runs where a token can publish, so it uses no packages and takes built files by name only.
// Among them, a link could lead to that token, and a `package.json`, `.npmrc` or `.git` would change
// what npm does.
// Any job of a run can also replace an artifact that another one uploaded. So each job gives the
// digests of its files as an output, which no other job can set, and SHA256S has all of these, as
// scripts/sha256s.sh prints them. A file with another digest, or with none, stops the release.
//
//   take-built.ts npm <built> <out>         a folder for each npm package
//   take-built.ts libraries <built> <out>   the libraries, for scripts/build-wheels.sh
//   take-built.ts image <built> <out>       the archives, for docker/Dockerfile
//   take-built.ts wheels <built> <out>      the Python wheels
//   take-built.ts release <built> <out>     the files of the GitHub release, those wheels included
//
// <built> has a folder for each artifact of .github/workflows/publish.yml.
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { toJavaScript } from "./build-js.ts";

const root = path.resolve(import.meta.dirname, "..");
const source = path.join(root, "packages/talonsearch");
const pkg = JSON.parse(fs.readFileSync(path.join(source, "package.json"), "utf8")) as {
  name: string;
  version: string;
  license: string;
  repository: { type: string; url: string };
  optionalDependencies: Record<string, string>;
};
const LIBRARIES: Record<string, string> = {
  linux: "libtalonsearch_ffi.so",
  darwin: "libtalonsearch_ffi.dylib",
  win32: "talonsearch_ffi.dll",
};

// The platforms in the names of the wheels that scripts/build-wheels.sh makes.
const WHEELS = [
  "any",
  "macosx_10_12_x86_64",
  "macosx_11_0_arm64",
  "manylinux_2_34_aarch64",
  "manylinux_2_34_x86_64",
  "win_amd64",
];

// Python has its own spelling of a version such as 1.0.0-rc.1, and setuptools names the wheels by it.
const pythonVersion = pkg.version
  .replace(/-(alpha|beta|rc)\.(\d+)$/, "$1$2")
  .replace("alpha", "a")
  .replace("beta", "b");

const [what, built, out] = process.argv.slice(2);
const KINDS = ["npm", "libraries", "image", "wheels", "release"];
if (!what || !KINDS.includes(what) || !built || !out) {
  console.error(`usage: take-built.ts ${KINDS.join("|")} <built> <out>`);
  process.exit(2);
}

const digests = new Map<string, string>();
function addDigestLines(sourceName: string, raw: string): void {
  const trimmed = raw.trim();
  if (!trimmed) {
    return;
  }
  const tokens = trimmed.split(/\s+/);
  if (tokens.length % 2 !== 0) {
    throw new Error(`${sourceName} has an unpaired token`);
  }
  for (let i = 0; i < tokens.length; i += 2) {
    const digest = tokens[i] ?? "";
    const file = tokens[i + 1] ?? "";
    if (!/^[0-9a-f]{64}$/.test(digest)) {
      throw new Error(`${sourceName} has invalid digest: ${digest}`);
    }
    if (!/^[\w./+=-]+$/.test(file) || !file.includes("/")) {
      throw new Error(`${sourceName} has invalid file name: ${file}`);
    }
    if ((digests.get(file) ?? digest) !== digest) {
      throw new Error(`SHA256S has two digests for ${file}`);
    }
    digests.set(file, digest);
  }
}

function addDigestSource(sourceName: string, raw: string): void {
  const trimmed = raw.trim();
  if (!trimmed) {
    return;
  }
  if (trimmed.startsWith("{")) {
    const parsed: unknown = JSON.parse(trimmed);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new Error(`${sourceName} JSON must be an object of digest strings`);
    }
    for (const [key, value] of Object.entries(parsed)) {
      if (typeof value !== "string") {
        throw new Error(`${sourceName}.${key} must be a string`);
      }
      addDigestLines(`${sourceName}.${key}`, value);
    }
    return;
  }
  addDigestLines(sourceName, trimmed);
}

for (const [envName, envValue] of Object.entries(process.env)) {
  if ((envName === "SHA256S" || envName.startsWith("SHA256S_")) && envValue) {
    addDigestSource(envName, envValue);
  }
}

function folder(name: string): string {
  const dir = path.join(String(out), name);
  fs.mkdirSync(dir, { recursive: true });
  return dir;
}

function take(artifact: string, file: string, to: string): void {
  const dir = path.join(String(built), artifact);
  const from = path.join(dir, file);
  const folders = [String(built), dir, path.dirname(from)].every((d) =>
    fs.lstatSync(d).isDirectory(),
  );
  if (!folders || !fs.lstatSync(from).isFile()) {
    throw new Error(`${from} is not a plain file`);
  }
  const bytes = fs.readFileSync(from);
  if (digests.get(`${artifact}/${file}`) !== createHash("sha256").update(bytes).digest("hex")) {
    throw new Error(`${from} is not the file that its job made, going by SHA256S`);
  }
  fs.writeFileSync(path.join(to, file), bytes);
}

const natives = Object.keys(pkg.optionalDependencies).map((name) => {
  const [, platform = "", os = "", cpu = ""] =
    /^@bompus\/talonsearch-((\w+)-(\w+))$/.exec(name) ?? [];
  const library = LIBRARIES[os];
  if (!library) {
    throw new Error(`packages/talonsearch/package.json names an unknown platform: ${name}`);
  }
  return { name, platform, os, cpu, library };
});

if (fs.existsSync(out)) {
  throw new Error(`${out} exists; name a new folder`);
}
if (what === "npm") {
  for (const { name, platform, os, cpu, library } of natives) {
    const dir = folder(name);
    take(`npm-${platform}`, library, dir);
    fs.copyFileSync(path.join(root, "LICENSE"), path.join(dir, "LICENSE"));
    const files = [library, "LICENSE", "README.md"];
    const notice = (file: string, from: string): void => {
      fs.copyFileSync(path.join(root, from), path.join(dir, file));
      files.push(file);
    };
    notice("LICENSE-third-party.txt", "packages/LICENSE-third-party.txt");
    // The libraries with Bun's allocator in them.
    if (os === "linux") {
      notice("LICENSE-bun-malloc", "crates/bun-malloc/LICENSE");
    }
    // The one library that publish.yml builds with Bun's zstd.
    if (platform === "linux-x64") {
      notice("LICENSE-bun-zstd", "native/bun-zstd/LICENSE");
    }
    const manifest = {
      name,
      version: pkg.version,
      description: `Precompiled native FFI library for TalonSearch (${platform})`,
      license: pkg.license,
      repository: pkg.repository,
      os: [os],
      cpu: [cpu],
      files,
    };
    fs.writeFileSync(path.join(dir, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
    fs.writeFileSync(
      path.join(dir, "README.md"),
      `# ${name}\n\nPrecompiled native FFI binary (\`${library}\`) for [talonsearch](https://github.com/bompus/talonsearch). Installed automatically as an \`optionalDependency\` of \`talonsearch\`.\n`,
    );
  }
  const dir = folder(pkg.name);
  for (const file of ["package.json", "README.md", "LICENSE"]) {
    fs.copyFileSync(path.join(source, file), path.join(dir, file));
  }
  const notice = "LICENSE-third-party.txt";
  fs.copyFileSync(path.join(root, "packages", notice), path.join(dir, notice));
  const dist = folder(path.join(pkg.name, "dist"));
  for (const engine of ["", "-en", "-bundle", "-bundle-en"]) {
    take("npm-wasm", `talonsearch${engine}.wasm`, dist);
  }
  for (const subdir of ["", "browser"]) {
    const src = path.join(source, "src", subdir);
    folder(path.join(pkg.name, "dist", subdir));
    for (const file of fs.readdirSync(src)) {
      if (!file.endsWith(".ts")) {
        continue;
      }
      const name = path.posix.join(subdir, path.basename(file, ".ts"));
      const js = toJavaScript(fs.readFileSync(path.join(src, file), "utf8"));
      fs.writeFileSync(path.join(dist, `${name}.js`), js);
      take("npm-types", `${name}.d.ts`, dist);
    }
  }
} else if (what === "libraries") {
  for (const { platform, library } of natives) {
    take(`npm-${platform}`, library, folder(`npm-${platform}`));
  }
} else {
  const dir = folder("");
  for (const { platform, os } of natives) {
    if (what === "release" || (what === "image" && os === "linux")) {
      take(`release-${platform}`, `talonsearch-v${pkg.version}-${platform}.tar.gz`, dir);
    }
  }
  for (const platform of what === "image" ? [] : WHEELS) {
    take("release-python", `talonsearch-${pythonVersion}-py3-none-${platform}.whl`, dir);
  }
  if (what === "release") {
    take("release-android", `talonsearch-android-v${pkg.version}.aar`, dir);
  }
}
