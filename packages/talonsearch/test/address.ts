import type { ChildProcess } from "node:child_process";

/** Waits until a server that was told to take any free port, such as `127.0.0.1:0`, says which one it got. Its
 * stderr must be a pipe. A port that a test picks by itself can be taken by another test or program. */
export function addressOf(server: ChildProcess): Promise<string> {
  return new Promise((resolve, reject) => {
    let said = "";
    // Read on after that, or the pipe gets full.
    server.stderr?.on("data", (chunk: Buffer) => {
      said += said.length < 10_000 ? String(chunk) : "";
      const address = /listening on http:\/\/([\d.]+:\d+)/.exec(said)?.[1];
      if (address) {
        resolve(address);
      }
    });
    server.once("exit", (code) => reject(new Error(`the server ended with ${code}: ${said}`)));
  });
}
