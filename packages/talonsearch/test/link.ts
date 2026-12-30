// A database's address that a test can cut, or lead to another server, and the programs that use it.
import { spawn, type ChildProcess } from "node:child_process";
import net from "node:net";
import path from "node:path";
import { TalonNativeIndex } from "../src/native.ts";
import type { AnyDoc } from "../src/types.ts";
import { BIN, exe, until } from "./cli.ts";

export interface Link {
  /** The port that a new connection goes to, or 0 for none. `first` is what the program sent first; a
   * server that speaks first must not need it. */
  to: (first?: string) => number;
  /** Ends every connection. */
  cut(): void;
  close(): void;
}

/** `clientFirst` says that the program speaks first, as with PostgreSQL. */
export async function openLink(port: number, to: Link["to"], clientFirst = false): Promise<Link> {
  const open = new Set<net.Socket>();
  const link: Link = {
    to,
    cut: () => open.forEach((s) => s.destroy()),
    close() {
      server.close();
      this.cut();
    },
  };
  const server = net.createServer((c) => {
    open.add(c);
    c.on("error", () => {}).on("close", () => open.delete(c));
    const join = (first?: Buffer): void => {
      const target = link.to(first?.toString("latin1"));
      if (target === 0) {
        c.destroy();
        return;
      }
      const up = net.connect(target, "127.0.0.1");
      open.add(up);
      up.on("error", () => {}).on("close", () => {
        open.delete(up);
        c.destroy();
      });
      c.on("close", () => up.destroy());
      if (first) {
        up.write(first);
      }
      up.pipe(c);
      c.pipe(up);
    };
    if (clientFirst) {
      c.once("data", join);
    } else {
      join();
    }
  });
  await new Promise<void>((done) => server.listen(port, "127.0.0.1", done));
  return link;
}

export interface Program {
  log: () => string;
  process: ChildProcess;
  /** Waits until the output has `text`. */
  says(text: string): Promise<unknown>;
  stop(): Promise<void>;
}

/** Starts `talonsearch` or one of the followers beside it. */
export function start(
  name: string,
  args: string[],
  cwd: string,
  url = "",
  extraEnv?: Record<string, string>,
): Program {
  let log = "";
  const p = spawn(path.join(path.dirname(BIN), name + exe), args, {
    cwd,
    env: { ...process.env, DATABASE_URL: url, MYSQL_URL: "", ...extraEnv },
  });
  p.stdout.on("data", (c) => (log += String(c)));
  p.stderr.on("data", (c) => (log += String(c)));
  const gone = new Promise<void>((done) => p.once("exit", () => done()));
  return {
    log: () => log,
    process: p,
    says: (text) =>
      until(
        () => `"${text}" in: ${log}`,
        async () => log.includes(text),
      ),
    stop: () => {
      p.kill("SIGTERM");
      return gone;
    },
  };
}

/** Every document of an index, also while a program writes to it, by its ID. */
export function documents(dir: string): Record<string, AnyDoc> {
  using index = TalonNativeIndex.openReadOnlyLive<AnyDoc>(dir);
  const { hits } = index.search("*", { limit: 1000, include_docs: true });
  return Object.fromEntries(hits.map((h) => [String(h.id), h.doc ?? {}]));
}
