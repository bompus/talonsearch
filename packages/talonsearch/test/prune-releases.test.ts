import { afterEach, describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const SCRIPT = path.resolve(import.meta.dir, "../../../scripts/prune-releases.sh");
const dirs: string[] = [];

afterEach(() => {
  for (const d of dirs.splice(0)) {
    fs.rmSync(d, { recursive: true, force: true });
  }
});

function setup(pins: Record<string, string>) {
  const share = fs.mkdtempSync(path.join(os.tmpdir(), "talon_prune_"));
  dirs.push(share);
  fs.mkdirSync(path.join(share, "releases"));
  fs.mkdirSync(path.join(share, "pins"));
  for (const [name, content] of Object.entries(pins)) {
    fs.writeFileSync(path.join(share, "pins", name), content);
  }
  let clock = 1_700_000_000;
  return {
    /** Adds a release the way an install does, then prunes. */
    install(sha: string) {
      const dir = path.join(share, "releases", sha);
      fs.mkdirSync(dir);
      clock += 60;
      fs.utimesSync(dir, clock, clock);
      return spawnSync("bash", [SCRIPT, share, sha], { encoding: "utf8" });
    },
    releases: () => fs.readdirSync(path.join(share, "releases")).toSorted(),
  };
}

const sha = (c: string): string => c.repeat(12);

describe.skipIf(process.platform !== "linux")("prune-releases.sh", () => {
  test("a pinned release survives several installs and an unpinned one does not", () => {
    const s = setup({ "app-one": `${sha("a")}\n`, "app-two": `${"c".repeat(40)}\n` });
    for (const c of ["a", "b", "c", "d", "e", "f"]) {
      expect(s.install(sha(c)).status).toBe(0);
    }
    expect(s.releases()).toEqual([sha("a"), sha("c"), sha("e"), sha("f")]);
    const behind = s.install(sha("7")).stderr;
    expect(behind).toContain(`app-one still uses ${sha("a")}, not the new ${sha("7")}`);
  });

  test("hidden pin files and `-dirty` pins count too", () => {
    const s = setup({ ".app-one": sha("a"), "app-two": `${"b".repeat(40)}-dirty` });
    for (const name of [sha("a"), `${sha("b")}-dirty`, sha("c"), sha("d"), sha("e")]) {
      expect(s.install(name).status).toBe(0);
    }
    expect(s.releases()).toEqual([sha("a"), `${sha("b")}-dirty`, sha("d"), sha("e")]);
  });

  test("a malformed or empty pin stops pruning instead of deleting", () => {
    for (const content of ["", "latest\n", "../../x\n"]) {
      const s = setup({ app: content });
      s.install(sha("a"));
      s.install(sha("b"));
      const r = s.install(sha("c"));
      expect(r.status).toBe(1);
      expect(r.stderr).toContain("nothing was pruned");
      expect(s.releases()).toEqual([sha("a"), sha("b"), sha("c")]);
    }
  });

  test("a pin whose release is missing is reported", () => {
    const s = setup({ app: sha("9") });
    const r = s.install(sha("a"));
    expect(r.status).toBe(0);
    expect(r.stderr).toContain("app pins 999999999999, which is not installed");
  });
});
