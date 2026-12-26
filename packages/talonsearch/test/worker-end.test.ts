import { expect, test } from "bun:test";
import path from "node:path";
import { resolveNativeLibraryPath } from "../src/native.ts";

// Node.js runs the same program in scripts/test-node-napi.mjs.
for (const client of ["native.ts", "native-bun.ts"]) {
  for (const end of ["return", "exit", "terminate"]) {
    test(`${client}: the library works on after the worker that loaded it has ended (${end})`, async () => {
      const program = path.join(import.meta.dir, "worker-end.mjs");
      const module = path.join(import.meta.dir, "../src", client);
      const run = Bun.spawn([process.execPath, program, module, resolveNativeLibraryPath(), end], {
        stdout: "pipe",
        stderr: "pipe",
      });
      const [out, err] = await Promise.all([run.stdout.text(), run.stderr.text()]);
      expect({ err, code: await run.exited }).toEqual({ err: "", code: 0 });
      expect(out).toContain("the library still works");
    }, 60_000);
  }
}
