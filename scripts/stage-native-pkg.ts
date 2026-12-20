// Stages a publish-ready `@talonsearch/<os>-<cpu>` platform package directory from a compiled
// `libtalonsearch_ffi` shared library artifact for npm OIDC publishing.
// Usage: bun scripts/stage-native-pkg.ts --os linux --cpu x64 --lib target/release/libtalonsearch_ffi.so --out dist/linux-x64
import fs from "node:fs";
import path from "node:path";

function argVal(flag: string): string {
  const idx = process.argv.indexOf(flag);
  const val = idx >= 0 ? process.argv[idx + 1] : undefined;
  if (!val) {
    console.error(`missing required ${flag}`);
    process.exit(2);
  }
  return val;
}

const osName = argVal("--os");
const cpuName = argVal("--cpu");
const libPath = argVal("--lib");
const outDir = argVal("--out");

const rootPkg = JSON.parse(
  fs.readFileSync(path.resolve(import.meta.dir, "../packages/talonsearch/package.json"), "utf8"),
) as { version: string; license: string; repository: { type: string; url: string } };

const libFilename = path.basename(libPath);
fs.mkdirSync(outDir, { recursive: true });
fs.copyFileSync(libPath, path.join(outDir, libFilename));
fs.copyFileSync(path.resolve(import.meta.dir, "../LICENSE"), path.join(outDir, "LICENSE"));

const pkgName = `@talonsearch/${osName}-${cpuName}`;
const manifest = {
  name: pkgName,
  version: rootPkg.version,
  description: `Precompiled native FFI library for TalonSearch (${osName}-${cpuName})`,
  license: rootPkg.license,
  repository: rootPkg.repository,
  os: [osName],
  cpu: [cpuName],
  files: [libFilename, "LICENSE", "README.md"],
};
fs.writeFileSync(path.join(outDir, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
fs.writeFileSync(
  path.join(outDir, "README.md"),
  `# ${pkgName}\n\nPrecompiled native FFI binary (\`${libFilename}\`) for [talonsearch](https://github.com/bompus/talonsearch). Installed automatically as an \`optionalDependency\` of \`talonsearch\`.\n`,
);
console.log(`staged ${pkgName}@${rootPkg.version} -> ${outDir}`);
