import net from "node:net";
import type {
  DocInput,
  SearchRequest,
  SearchResponse,
  SegmentMeta,
  SimpleSearchOptions,
} from "./types.ts";

export type IpcConnectOptions = { host: string; port: number } | { path: string };

interface IpcResponse {
  ok: boolean;
  search?: SearchResponse;
  meta?: SegmentMeta;
  count?: number;
  error?: string;
}

/**
 * Persistent low-latency line-framed IPC client for `talonsearchd` (`--ipc-addr` or `--ipc-unix`).
 * Avoids HTTP header parsing overhead when multiple worker processes share one daemon.
 */
export class TalonIpcClient {
  private readonly sock: net.Socket;
  private buf = "";
  private readonly queue: { resolve: (r: IpcResponse) => void; reject: (e: Error) => void }[] = [];

  private constructor(sock: net.Socket) {
    this.sock = sock;
    this.sock.setNoDelay(true);
    this.sock.on("data", (chunk: Buffer) => {
      this.buf += chunk.toString("utf8");
      let nl = this.buf.indexOf("\n");
      while (nl >= 0) {
        const line = this.buf.slice(0, nl);
        this.buf = this.buf.slice(nl + 1);
        const waiter = this.queue.shift();
        if (waiter) {
          try {
            waiter.resolve(JSON.parse(line) as IpcResponse);
          } catch (err) {
            waiter.reject(err instanceof Error ? err : new Error(String(err)));
          }
        }
        nl = this.buf.indexOf("\n");
      }
    });
    this.sock.on("error", (err) => {
      while (this.queue.length > 0) {
        this.queue.shift()?.reject(err);
      }
    });
  }

  static connect(opts: IpcConnectOptions): Promise<TalonIpcClient> {
    return new Promise((resolve, reject) => {
      const sock =
        "path" in opts
          ? net.createConnection({ path: opts.path })
          : net.createConnection({ host: opts.host, port: opts.port });
      sock.once("connect", () => resolve(new TalonIpcClient(sock)));
      sock.once("error", reject);
    });
  }

  private async send(envelope: Record<string, unknown>): Promise<IpcResponse> {
    const resp = await new Promise<IpcResponse>((resolve, reject) => {
      this.queue.push({ resolve, reject });
      this.sock.write(`${JSON.stringify(envelope)}\n`);
    });
    if (!resp.ok) {
      throw new Error(resp.error ?? "talonsearch IPC error");
    }
    return resp;
  }

  async search(index: string, query: string, opts?: SimpleSearchOptions): Promise<SearchResponse> {
    const r = await this.send({ index, op: "search_parsed", query, ...opts });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  async searchStructured(index: string, request: SearchRequest): Promise<SearchResponse> {
    const r = await this.send({ index, op: "search", request });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  async upsert(index: string, doc: DocInput): Promise<void> {
    await this.send({ index, op: "upsert", doc });
  }

  async delete(index: string, id: number): Promise<void> {
    await this.send({ index, op: "delete", id });
  }

  async compact(index: string, threads = 4): Promise<SegmentMeta> {
    const r = await this.send({ index, op: "compact", threads });
    if (!r.meta) {
      throw new Error("compact returned no metadata");
    }
    return r.meta;
  }

  close(): void {
    this.sock.destroy();
  }
}
