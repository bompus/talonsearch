// What the tests of copies share: servers as real processes, a network between them that can fail, and a
// comparison of everything that two servers have.
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";

export const SECRET = "the-secret-of-these-tests";
const exe = process.platform === "win32" ? ".exe" : "";
export const BIN =
  process.env["TALONSEARCHD"] ??
  path.resolve(import.meta.dir, `../../../target/release/talonsearchd${exe}`);

/** Test runs side by side can each be given a range. */
let lastPort = Number(
  process.env["TALONSEARCH_TEST_PORT"] ?? 20_000 + Math.floor(Math.random() * 12_000),
);

/** A free port below those that systems hand out by themselves. */
export async function freePort(): Promise<number> {
  for (;;) {
    const port = ++lastPort;
    const free = await new Promise<boolean>((resolve) => {
      const s = net.createServer().once("error", () => resolve(false));
      s.listen(port, "127.0.0.1", () => s.close(() => resolve(true)));
    });
    if (free) {
      return port;
    }
  }
}

export async function until(what: string, check: () => Promise<boolean>, seconds = 30) {
  const end = Date.now() + seconds * 1000;
  while (!(await check().catch(() => false))) {
    if (Date.now() > end) {
      throw new Error(`timed out waiting until ${what}`);
    }
    await Bun.sleep(10);
  }
}

export type Doc = { id: number; title: string; body: string; year: number; status: string };

/** Documents whose words depend on `round`, so that a mix of two rounds shows. */
export function docs(from: number, to: number, round: number): Doc[] {
  const words = ["mug", "plate", "spoon", "kettle", "pan"];
  return Array.from({ length: to - from }, (_, i) => {
    const id = from + i;
    return {
      id,
      title: `${words[id % 5]} round${round}`,
      body: `${words[(id + round) % 5]} text `.repeat((id % 4) + 1),
      year: 2000 + round,
      status: id % 3 ? "active" : "archived",
    };
  });
}

export class Server {
  proc: ChildProcess | undefined;
  /** What it wrote to stderr since it was created. */
  log = "";
  readonly url: string;
  readonly dir: string;
  readonly port: number;
  readonly env: Record<string, string>;
  /** Comes before the program, such as `strace`. */
  wrapper: string[] = [];

  private constructor(dir: string, port: number, env: Record<string, string>) {
    this.dir = dir;
    this.port = port;
    this.env = env;
    this.url = `http://127.0.0.1:${port}`;
  }

  static async create(dir: string, env: Record<string, string>): Promise<Server> {
    fs.mkdirSync(dir, { recursive: true });
    return new Server(dir, await freePort(), env);
  }

  /** Starts it, and waits until it listens unless it ends first. */
  async start(): Promise<boolean> {
    const args = [BIN, "--data-dir", this.dir, "--http", `127.0.0.1:${this.port}`];
    const [first = BIN, ...rest] = [...this.wrapper, ...args];
    const proc = spawn(first, rest, {
      stdio: ["ignore", "pipe", "pipe"],
      env: { ...process.env, ...this.env },
    });
    this.proc = proc;
    proc.stderr.on("data", (d) => (this.log += d));
    return await new Promise((resolve) => {
      proc.stdout.on("data", (d) => `${d}`.includes("READY") && resolve(true));
      proc.once("exit", () => resolve(false));
    });
  }

  get running(): boolean {
    return this.proc?.exitCode === null && this.proc.signalCode === null;
  }

  async stop(signal: NodeJS.Signals = "SIGKILL") {
    const proc = this.proc;
    if (proc && this.running) {
      const gone = new Promise((resolve) => proc.once("exit", resolve));
      proc.kill(signal);
      await gone;
    }
  }

  async call(method: string, route: string, body?: unknown): Promise<any> {
    const res = await fetch(this.url + route, {
      method,
      body: body === undefined ? null : JSON.stringify(body),
      signal: AbortSignal.timeout(20_000),
    });
    return await res.json();
  }

  /** Writes documents that become a segment of their own. */
  async segment(index: string, documents: Doc[]) {
    for (const [route, body] of [
      ["documents", documents],
      ["flush", undefined],
    ] as const) {
      const res = await this.call("POST", `/indexes/${index}/${route}`, body);
      if (!res.ok) {
        throw new Error(`the server refused ${route}: ${JSON.stringify(res)}`);
      }
    }
  }

  /** Every document up to `ids`, and what searches find with which scores. */
  async content(index: string, ids: number, scores = true): Promise<string> {
    const all = Array.from({ length: ids }, (_, i) => i + 1);
    const got = await this.call("POST", `/indexes/${index}/documents/get`, { ids: all });
    if (!got.ok) {
      return got.code;
    }
    const requests = ["mug", "kettle | pan", '"spoon text"', "round1", "round2", "spo*", "*ettl*"];
    const found = await this.call("POST", `/indexes/${index}/msearch`, {
      requests: requests.map((q) => ({
        q,
        limit: 1000,
        need_exact_total: true,
        need_facets: true,
      })),
    });
    const hits = found.results.map((r: any) => ({
      ...r,
      hits: scores
        ? r.hits
        : r.hits.map((h: any) => h.id).toSorted((a: number, b: number) => a - b),
    }));
    return JSON.stringify([got.docs, hits]);
  }
}

/** What to do with a request of the copy, which has the given number. */
export type Rule = (request: string, n: number) => Fault | undefined | Promise<Fault | undefined>;
/** `cut` closes both ends. `half` lets a part of the answer through first. `drop` loses the request,
 * `mute` the answer: the connection stays open. */
export type Fault = "cut" | "half" | "drop" | "mute";

/** The network between a copy and its leader. */
export class Network {
  requests = 0;
  /** The last requests and answers, for a test that fails. */
  recent: string[] = [];
  /** Bytes of answers that went through. */
  bytes = 0;
  rule: Rule = () => undefined;
  /** Takes the start of an answer and may change it. */
  tamper: ((request: string, answer: Buffer) => Buffer) | undefined;
  private open = new Set<net.Socket>();
  readonly port: number;
  private readonly server: net.Server;

  private constructor(port: number, server: net.Server) {
    this.port = port;
    this.server = server;
  }

  static async to(target: number): Promise<Network> {
    const port = await freePort();
    let self: Network;
    const server = net.createServer((copy) => self.connect(copy, target));
    self = new Network(port, server);
    await new Promise<void>((resolve) => server.listen(port, "127.0.0.1", resolve));
    return self;
  }

  get url(): string {
    return `http://127.0.0.1:${this.port}`;
  }

  /** Ends every connection. */
  cut() {
    for (const s of this.open) {
      s.destroy();
    }
  }

  private note(what: string) {
    this.recent.push(`${(performance.now() / 1000).toFixed(2)} ${what}`);
    this.recent.splice(0, this.recent.length - 40);
  }

  close() {
    this.cut();
    this.server.close();
  }

  private connect(copy: net.Socket, target: number) {
    const leader = net.connect(target, "127.0.0.1");
    leader.setNoDelay(true);
    copy.setNoDelay(true);
    let fault: Fault | undefined;
    let request = "";
    let first = false;
    const end = () => {
      copy.destroy();
      leader.destroy();
      this.open.delete(copy);
      this.open.delete(leader);
    };
    for (const s of [copy, leader]) {
      this.open.add(s);
      s.on("error", end).on("close", end);
    }
    // A copy sends one request at a time, which is one packet.
    copy.on("data", (d) => {
      request = `${d}`.split("\r\n")[0] ?? "";
      first = true;
      const n = ++this.requests;
      this.note(`> ${request}`);
      Promise.resolve(this.rule(request, n)).then((f) => {
        fault = f;
        if (f === "cut") {
          end();
        } else if (f !== "drop") {
          leader.write(d);
        }
      }, end);
    });
    leader.on("data", (d: Buffer) => {
      let part = d;
      this.note(`< ${`${d.subarray(0, 40)}`.split("\r\n")[0]} ${d.length} ${fault ?? ""}`);
      if (first && this.tamper) {
        part = this.tamper(request, d);
      }
      first = false;
      if (fault === "half") {
        copy.write(part.subarray(0, Math.ceil(part.length / 2)), end);
      } else if (fault !== "mute") {
        this.bytes += part.length;
        if (!copy.write(part)) {
          leader.pause();
          copy.once("drain", () => leader.resume());
        }
      }
    });
  }
}

export type Pair = { leader: Server; copy: Server; network: Network };

/** A leader, and a copy that reaches it through a network. Neither is started. */
export async function pair(dir: string): Promise<Pair> {
  const secret = { TALONSEARCH_CLUSTER_SECRET: SECRET };
  const leader = await Server.create(path.join(dir, "leader"), secret);
  const network = await Network.to(leader.port);
  const copy = await Server.create(path.join(dir, "copy"), {
    ...secret,
    TALONSEARCH_LEADER: network.url,
  });
  return { leader, copy, network };
}

export async function endPair({ leader, copy, network }: Pair) {
  network.close();
  await Promise.all([leader.stop(), copy.stop()]);
}

/** Waits until the copy has what the leader has, document by document and score by score. */
export async function same(
  { leader, copy, network }: Pair,
  index = "docs",
  ids = 400,
  seconds = 30,
) {
  const want = await leader.content(index, ids);
  let got = "";
  await until(
    "the copy is like the leader",
    async () => {
      got = await copy.content(index, ids);
      return got === want;
    },
    seconds,
  ).catch((e: unknown) => {
    throw new Error(
      `${String(e)}\ncopy: ${got.slice(0, 300)}\nleader: ${want.slice(0, 300)}\n${copy.log}\n${network.recent.join("\n")}`,
    );
  });
}
