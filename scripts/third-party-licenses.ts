// Writes packages/LICENSE-third-party.txt: the licenses of the Rust crates in the released programs
// and libraries, on every platform of a release. Their licenses ask that the text goes along with a copy.
//   bun scripts/third-party-licenses.ts           write the file
//   bun scripts/third-party-licenses.ts --check   fail when it is out of date
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

type Package = {
  id: string;
  name: string;
  version: string;
  source: string | null;
  license: string | null;
  manifest_path: string;
  targets: { kind: string[] }[];
};
type Metadata = {
  packages: Package[];
  workspace_members: string[];
  resolve: {
    nodes: { id: string; deps: { pkg: string; dep_kinds: { kind: string | null }[] }[] }[];
  };
};

const root = path.resolve(import.meta.dir, "..");
const file = path.join(root, "packages/LICENSE-third-party.txt");
// Those of .github/workflows/publish.yml and scripts/build-android.sh.
const targets = [
  "aarch64-apple-darwin",
  "aarch64-linux-android",
  "aarch64-unknown-linux-gnu",
  "wasm32-unknown-unknown",
  "x86_64-apple-darwin",
  "x86_64-linux-android",
  "x86_64-pc-windows-msvc",
  "x86_64-unknown-linux-gnu",
];
const run = spawnSync(
  "cargo",
  [
    ...["metadata", "--locked", "--format-version", "1"],
    ...targets.flatMap((t) => ["--filter-platform", t]),
  ],
  { cwd: root, encoding: "utf8", maxBuffer: 1 << 28 },
);
if (run.status !== 0) {
  throw new Error(`cargo metadata failed: ${run.stderr || run.error}`);
}
const meta = JSON.parse(run.stdout) as Metadata;
const packages = new Map(meta.packages.map((p) => [p.id, p]));
const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n]));

// What is linked in: no build or test dependencies, and no macros, which only run in the compiler.
const linked = new Set<string>();
const visit = (id: string): void => {
  const isMacro = packages.get(id)?.targets.some((t) => t.kind.includes("proc-macro"));
  if (linked.has(id) || isMacro) {
    return;
  }
  linked.add(id);
  for (const dep of nodes.get(id)?.deps ?? []) {
    if (dep.dep_kinds.some((d) => d.kind === null)) {
      visit(dep.pkg);
    }
  }
};
meta.workspace_members.forEach(visit);

/** The license files of a crate, also those of other code that it holds. */
function licenseFiles(p: Package): string[] {
  const dir = path.dirname(p.manifest_path);
  const files = fs
    .readdirSync(dir, { recursive: true, withFileTypes: true })
    .filter((e) => e.isFile() && /^(?:un)?licen[sc]e|^copyright|^notice/i.test(e.name))
    .map((e) => path.join(e.parentPath, e.name))
    // Data for the tests of a crate can have another license, and no program has it.
    .filter((f) => !/^tests?(?:_data)?$/.test(path.relative(dir, f).split(path.sep)[0] ?? ""))
    .toSorted();
  // Of a choice of licenses that has MIT, MIT is the one we take.
  const mit = files.filter((f) => /^licen[sc]e-mit/i.test(path.basename(f)));
  const choice = (p.license ?? "").includes(" OR ") && !p.license?.includes(" AND ");
  return choice && mit.length > 0 ? mit : files;
}

function readLicense(name: string): string {
  return fs
    .readFileSync(name, "utf8")
    .replaceAll("\r\n", "\n")
    .replaceAll(/[ \t]+$/gm, "")
    .replace(/^\n+|\n+$/g, "");
}

// The standard library is in every program too, and is not a crate that Cargo lists.
const MIT = `Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.`;
// The names of signs in HTML, in crates/talonsearch-core/src/html_names.txt.
const WHATWG = `Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.`;
const texts = new Map([
  [`Copyright (c) The Rust Project Contributors\n\n${MIT}`, ["The Rust standard library"]],
  [
    `Copyright (c) WHATWG (Apple, Google, Mozilla, Microsoft)\n\n${WHATWG}`,
    ["The names of signs in the HTML standard"],
  ],
  [
    readLicense(path.join(root, "crates/talonsearch-core/src/fold/LICENSE-UNICODE")),
    ["The Unicode Character Database, from which the tables of accents are made"],
  ],
]);
const crates = [...linked]
  .map((id) => packages.get(id))
  .filter((p): p is Package => p !== undefined && p.source !== null)
  .toSorted((a, b) => (`${a.name} ${a.version}` < `${b.name} ${b.version}` ? -1 : 1));
for (const p of crates) {
  const name = `${p.name} ${p.version}`;
  const files = licenseFiles(p);
  if (files.length === 0) {
    throw new Error(`${name} (${p.license}) has no license file; add its text to this script`);
  }
  for (const f of files) {
    const text = readLicense(f);
    texts.set(text, [...new Set([...(texts.get(text) ?? []), name])]);
  }
}

const line = "-".repeat(80);
const made = `The programs and libraries of TalonSearch contain the software named here, under the license below
each group of names. scripts/third-party-licenses.ts makes this file.
${[...texts].map(([text, names]) => `\n${line}\n${names.join("\n")}\n${line}\n\n${text}\n`).join("")}`;
if (!process.argv.includes("--check")) {
  fs.writeFileSync(file, made);
} else if (!fs.existsSync(file) || fs.readFileSync(file, "utf8") !== made) {
  console.error(
    "packages/LICENSE-third-party.txt is out of date; run `bun scripts/third-party-licenses.ts`",
  );
  process.exit(1);
}
