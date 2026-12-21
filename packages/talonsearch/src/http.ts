import type {
  DocInput,
  IndexSchema,
  IndexStatsResponse,
  MultiSearchItem,
  SearchRequest,
  SearchResponse,
  SegmentMeta,
  SimpleSearchOptions,
} from "./types.ts";

export interface HttpClientOptions {
  /** Base URL of `talonsearchd`, e.g. `http://127.0.0.1:7700`. */
  baseUrl?: string;
  /** Optional Unix Domain Socket path (uses Bun's `fetch({ unix })`; throws on Node.js without a custom `fetch`). */
  unix?: string;
  /** Optional default headers sent on every request (e.g. `Authorization` behind a proxy). */
  headers?: Record<string, string>;
  /** Optional per-request timeout in milliseconds. */
  timeoutMs?: number;
  /** Optional custom `fetch` implementation. */
  fetch?: typeof fetch;
}

/** Typed HTTP error thrown by `TalonHttpClient` with status code and machine-readable `code`. */
export class TalonHttpError extends Error {
  readonly status: number;
  readonly code: string | undefined;
  readonly detail: string;

  constructor(status: number, detail: string, code?: string) {
    super(`talonsearch HTTP ${status}: ${detail}`);
    this.name = "TalonHttpError";
    this.status = status;
    this.code = code;
    this.detail = detail;
  }
}

interface BunFetchInit extends RequestInit {
  unix?: string;
}

interface BunSocketLike {
  write(data: string | Uint8Array): number;
  end(): void;
  unref?: () => void;
  ref?: () => void;
}

interface BunGlobalLike {
  connect(opts: {
    unix: string;
    socket: {
      data(socket: BunSocketLike, chunk: Uint8Array): void;
      close(socket: BunSocketLike): void;
      error(socket: BunSocketLike, err: Error): void;
    };
  }): Promise<BunSocketLike>;
}

const TEXT_DECODER = new TextDecoder();
const MAX_POOLED_BODY_BYTES = 60 * 1024;

interface PendingUnixReq {
  resolve: (res: { status: number; statusText: string; body: string }) => void;
  reject: (err: Error) => void;
  timer: ReturnType<typeof setTimeout> | undefined;
}

interface PooledUnixConn {
  socket: BunSocketLike;
  buf: Uint8Array;
  bufLen: number;
  headerEnd: number;
  contentLength: number;
  status: number;
  statusText: string;
  shouldClose: boolean;
  closed: boolean;
  pending: PendingUnixReq | null;
}

function findHeaderEnd(buf: Uint8Array, len: number): number {
  for (let i = 0; i + 3 < len; i++) {
    if (buf[i] === 13 && buf[i + 1] === 10 && buf[i + 2] === 13 && buf[i + 3] === 10) {
      return i + 4;
    }
  }
  return -1;
}

/**
 * Lightweight pooled HTTP/1.1 keep-alive client over `Bun.connect({ unix })`.
 * Bypasses Web Fetch `Request`/`Response` overhead on local Unix sockets while speaking
 * standard HTTP/1.1; idle sockets are `unref()`'d so they never block process exit.
 */
class BunUnixHttpPool {
  private readonly unixPath: string;
  private readonly extraHeaderBlock: string;
  private readonly idle: PooledUnixConn[] = [];
  private readonly bunApi: BunGlobalLike;
  private readonly maxIdle = 8;

  constructor(
    unixPath: string,
    extraHeaders: Record<string, string> | undefined,
    bunApi: BunGlobalLike,
  ) {
    this.unixPath = unixPath;
    let block = "";
    if (extraHeaders) {
      for (const [k, v] of Object.entries(extraHeaders)) {
        if (/[\r\n]/.test(k) || /[\r\n]/.test(v)) {
          throw new Error(`Invalid HTTP header containing CR/LF: ${JSON.stringify(k)}`);
        }
        block += `${k}: ${v}\r\n`;
      }
    }
    this.extraHeaderBlock = block;
    this.bunApi = bunApi;
  }

  private createConn(): Promise<PooledUnixConn> {
    let connRef: PooledUnixConn | null = null;
    const onData = (_sock: BunSocketLike, chunk: Uint8Array) => {
      const c = connRef;
      if (!c) {
        return;
      }
      const need = c.bufLen + chunk.byteLength;
      if (need > c.buf.byteLength) {
        let cap = c.buf.byteLength * 2;
        while (cap < need) {
          cap *= 2;
        }
        const next = new Uint8Array(cap);
        next.set(c.buf.subarray(0, c.bufLen));
        c.buf = next;
      }
      c.buf.set(chunk, c.bufLen);
      c.bufLen = need;

      if (c.headerEnd < 0) {
        const hend = findHeaderEnd(c.buf, c.bufLen);
        if (hend < 0) {
          return;
        }
        c.headerEnd = hend;
        const hdrText = TEXT_DECODER.decode(c.buf.subarray(0, hend - 4));
        const firstNl = hdrText.indexOf("\r\n");
        const statusLine = firstNl >= 0 ? hdrText.slice(0, firstNl) : hdrText;
        const sp1 = statusLine.indexOf(" ");
        const sp2 = sp1 >= 0 ? statusLine.indexOf(" ", sp1 + 1) : -1;
        c.status = sp1 >= 0 ? Number(statusLine.slice(sp1 + 1, sp2 >= 0 ? sp2 : undefined)) : 500;
        c.statusText = sp2 >= 0 ? statusLine.slice(sp2 + 1) : "";
        c.contentLength = 0;
        c.shouldClose = false;
        if (firstNl >= 0) {
          let pos = firstNl + 2;
          while (pos < hdrText.length) {
            const nextNl = hdrText.indexOf("\r\n", pos);
            const line = nextNl >= 0 ? hdrText.slice(pos, nextNl) : hdrText.slice(pos);
            const colon = line.indexOf(":");
            if (colon > 0) {
              const name = line.slice(0, colon).trim().toLowerCase();
              const val = line.slice(colon + 1).trim();
              if (name === "content-length") {
                c.contentLength = Number(val) || 0;
              } else if (name === "connection" && val.toLowerCase() === "close") {
                c.shouldClose = true;
              }
            }
            if (nextNl < 0) {
              break;
            }
            pos = nextNl + 2;
          }
        }
      }

      const totalNeeded = c.headerEnd + c.contentLength;
      if (c.bufLen >= totalNeeded && c.pending) {
        const body = TEXT_DECODER.decode(c.buf.subarray(c.headerEnd, totalNeeded));
        const status = c.status;
        const statusText = c.statusText;
        const req = c.pending;
        c.pending = null;
        if (req.timer !== undefined) {
          clearTimeout(req.timer);
        }

        const rem = c.bufLen - totalNeeded;
        if (rem > 0) {
          c.buf.copyWithin(0, totalNeeded, c.bufLen);
        }
        c.bufLen = rem;
        c.headerEnd = -1;
        c.contentLength = 0;

        if (c.shouldClose || c.closed || this.idle.length >= this.maxIdle) {
          c.closed = true;
          c.socket.end();
        } else {
          c.socket.unref?.();
          this.idle.push(c);
        }
        req.resolve({ status, statusText, body });
      }
    };

    const failConn = (err: Error) => {
      const c = connRef;
      if (!c) {
        return;
      }
      c.closed = true;
      const idx = this.idle.indexOf(c);
      if (idx >= 0) {
        this.idle.splice(idx, 1);
      }
      if (c.pending) {
        const req = c.pending;
        c.pending = null;
        if (req.timer !== undefined) {
          clearTimeout(req.timer);
        }
        req.reject(err);
      }
    };

    return this.bunApi
      .connect({
        unix: this.unixPath,
        socket: {
          data: onData,
          close() {
            failConn(new Error("talonsearch unix socket closed"));
          },
          error(_s, err) {
            failConn(err);
          },
        },
      })
      .then((socket) => {
        const conn: PooledUnixConn = {
          socket,
          buf: new Uint8Array(8192),
          bufLen: 0,
          headerEnd: -1,
          contentLength: 0,
          status: 0,
          statusText: "",
          shouldClose: false,
          closed: false,
          pending: null,
        };
        connRef = conn;
        return conn;
      });
  }

  async request(
    method: string,
    route: string,
    bodyStr: string | undefined,
    timeoutMs: number | undefined,
    canRetry: boolean,
  ): Promise<{ status: number; statusText: string; body: string }> {
    const bodyLen = bodyStr !== undefined ? Buffer.byteLength(bodyStr, "utf8") : 0;
    const payload =
      bodyStr !== undefined
        ? `${method} ${route} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: ${bodyLen}\r\n${this.extraHeaderBlock}\r\n${bodyStr}`
        : `${method} ${route} HTTP/1.1\r\nHost: localhost\r\n${this.extraHeaderBlock}\r\n`;

    const sendOn = async (
      conn: PooledUnixConn,
    ): Promise<{ status: number; statusText: string; body: string }> =>
      new Promise((resolve, reject) => {
        conn.socket.ref?.();
        let timer: ReturnType<typeof setTimeout> | undefined;
        if (timeoutMs !== undefined) {
          timer = setTimeout(() => {
            if (conn.pending) {
              conn.pending = null;
              conn.closed = true;
              conn.socket.end();
              reject(new Error(`talonsearch unix request timed out after ${timeoutMs}ms`));
            }
          }, timeoutMs);
        }
        conn.pending = { resolve, reject, timer };
        try {
          const written = conn.socket.write(payload);
          const expected = Buffer.byteLength(payload, "utf8");
          if (written < expected) {
            throw new Error(`talonsearch unix short write (${written}/${expected})`);
          }
        } catch (err) {
          conn.pending = null;
          if (timer !== undefined) {
            clearTimeout(timer);
          }
          conn.closed = true;
          conn.socket.end();
          reject(err instanceof Error ? err : new Error(String(err)));
        }
      });

    let reused = false;
    let conn: PooledUnixConn | undefined;
    while (this.idle.length > 0) {
      const candidate = this.idle.pop()!;
      if (!candidate.closed) {
        conn = candidate;
        reused = true;
        break;
      }
    }
    if (!conn) {
      conn = await this.createConn();
    }

    try {
      return await sendOn(conn);
    } catch (err) {
      if (reused && canRetry) {
        const fresh = await this.createConn();
        return await sendOn(fresh);
      }
      throw err;
    }
  }
}

function assertSafeDocId(id: number): void {
  if (!Number.isSafeInteger(id) || id < 0) {
    throw new RangeError(
      `document id ${String(id)} must be a non-negative safe integer (<= ${Number.MAX_SAFE_INTEGER})`,
    );
  }
}

/**
 * Zero-dependency universal HTTP / Unix Domain Socket client for `talonsearchd`.
 * Works on Bun, Node.js >=22.12, Deno, Cloudflare Workers, and browsers.
 */
export class TalonHttpClient {
  private readonly baseUrl: string;
  private readonly unix: string | undefined;
  private readonly unixPool: BunUnixHttpPool | undefined;
  private readonly getHeaders: Record<string, string> | undefined;
  private readonly jsonHeaders: Record<string, string>;
  private readonly timeoutMs: number | undefined;
  private readonly fetchImpl: typeof fetch;

  constructor(options: HttpClientOptions = {}) {
    const bunGlobal = (globalThis as { Bun?: BunGlobalLike }).Bun;
    if (options.unix && !options.fetch && !bunGlobal) {
      throw new Error(
        "TalonHttpClient `unix` socket transport requires Bun (or a custom `fetch` implementation). On Node.js, use TCP `baseUrl` or `talonsearch/native` (`openReadOnlyLive`).",
      );
    }
    this.baseUrl = (options.baseUrl ?? "http://127.0.0.1:7700").replace(/\/+$/, "");
    this.unix = options.unix;
    this.unixPool =
      options.unix && !options.fetch && bunGlobal && typeof bunGlobal.connect === "function"
        ? new BunUnixHttpPool(options.unix, options.headers, bunGlobal)
        : undefined;
    this.getHeaders =
      options.headers && Object.keys(options.headers).length > 0
        ? { ...options.headers }
        : undefined;
    this.jsonHeaders = { ...options.headers, "content-type": "application/json" };
    this.timeoutMs = options.timeoutMs;
    this.fetchImpl = options.fetch ?? globalThis.fetch;
  }

  private async requestJson<T>(method: string, route: string, body?: unknown): Promise<T> {
    const hasBody = body !== undefined;
    const bodyStr = hasBody ? JSON.stringify(body) : undefined;
    if (this.unixPool && (bodyStr === undefined || bodyStr.length <= MAX_POOLED_BODY_BYTES)) {
      const canRetry = method === "GET" || route.endsWith("/search") || route.endsWith("/msearch");
      const res = await this.unixPool.request(method, route, bodyStr, this.timeoutMs, canRetry);
      if (res.status >= 200 && res.status < 300) {
        try {
          return JSON.parse(res.body) as T;
        } catch {
          throw new TalonHttpError(res.status, "expected JSON response", "invalid_response");
        }
      }
      let errMsg: string | undefined;
      let errCode: string | undefined;
      try {
        const parsed = JSON.parse(res.body) as { error?: string; code?: string };
        errMsg = parsed.error;
        errCode = parsed.code;
      } catch {
        errMsg = res.body.trim().slice(0, 1000) || undefined;
      }
      throw new TalonHttpError(res.status, errMsg ?? res.statusText, errCode);
    }

    const init: BunFetchInit = {
      method,
      headers: hasBody ? this.jsonHeaders : this.getHeaders,
      body: bodyStr,
      signal: this.timeoutMs !== undefined ? AbortSignal.timeout(this.timeoutMs) : undefined,
    };
    if (this.unix) {
      init.unix = this.unix;
    }
    const resp = await this.fetchImpl(`${this.baseUrl}${route}`, init);
    if (resp.ok) {
      try {
        return (await resp.json()) as T;
      } catch {
        throw new TalonHttpError(resp.status, "expected JSON response", "invalid_response");
      }
    }
    const raw = await resp.text();
    let errMsg: string | undefined;
    let errCode: string | undefined;
    try {
      const parsed = JSON.parse(raw) as { error?: string; code?: string };
      errMsg = parsed.error;
      errCode = parsed.code;
    } catch {
      errMsg = raw.trim().slice(0, 1000) || undefined;
    }
    throw new TalonHttpError(resp.status, errMsg ?? resp.statusText, errCode);
  }

  async health(): Promise<{ ok: boolean; version: string; git_sha?: string; indexes: string[] }> {
    return this.requestJson("GET", "/health");
  }

  async listIndexes(): Promise<string[]> {
    return this.requestJson("GET", "/indexes");
  }

  async stats(index: string): Promise<IndexStatsResponse> {
    return this.requestJson("GET", `/indexes/${encodeURIComponent(index)}/stats`);
  }

  async createIndex(
    name: string,
    opts?: { schema?: IndexSchema; jsonl_path?: string; threads?: number },
  ): Promise<{ ok: boolean; meta: SegmentMeta }> {
    return this.requestJson("POST", `/indexes/${encodeURIComponent(name)}`, opts ?? {});
  }

  async deleteIndex(name: string): Promise<{ ok: boolean }> {
    return this.requestJson("DELETE", `/indexes/${encodeURIComponent(name)}`);
  }

  async upsert(
    index: string,
    docs: DocInput | DocInput[],
  ): Promise<{ ok: boolean; count: number }> {
    if (Array.isArray(docs)) {
      for (const d of docs) {
        assertSafeDocId(d.id);
      }
    } else {
      assertSafeDocId(docs.id);
    }
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/documents`, docs);
  }

  /** Bulk-ingest a batch directly as a sorted immutable L1 segment (bypasses L0 WAL). */
  async ingestSegment(
    index: string,
    docs: DocInput[],
    opts?: { threads?: number },
  ): Promise<{ ok: boolean; count: number }> {
    for (const d of docs) {
      assertSafeDocId(d.id);
    }
    const qs = opts?.threads
      ? `?mode=segment&threads=${Math.max(1, Math.trunc(opts.threads))}`
      : "?mode=segment";
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/documents${qs}`, docs);
  }

  async getDoc(index: string, id: number): Promise<DocInput | null> {
    assertSafeDocId(id);
    try {
      return await this.requestJson<DocInput>(
        "GET",
        `/indexes/${encodeURIComponent(index)}/documents/${id}`,
      );
    } catch (err) {
      if (
        err instanceof TalonHttpError &&
        err.status === 404 &&
        err.code === "document_not_found"
      ) {
        return null;
      }
      throw err;
    }
  }

  async getDocs(index: string, ids: number[]): Promise<(DocInput | null)[]> {
    for (const id of ids) {
      assertSafeDocId(id);
    }
    const resp = await this.requestJson<{ ok: boolean; docs: (DocInput | null)[] }>(
      "POST",
      `/indexes/${encodeURIComponent(index)}/documents/get`,
      { ids },
    );
    return resp.docs;
  }

  async delete(index: string, id: number): Promise<{ ok: boolean }> {
    assertSafeDocId(id);
    return this.requestJson("DELETE", `/indexes/${encodeURIComponent(index)}/documents/${id}`);
  }

  async deleteBatch(index: string, ids: number[]): Promise<{ ok: boolean; count: number }> {
    for (const id of ids) {
      assertSafeDocId(id);
    }
    return this.requestJson("DELETE", `/indexes/${encodeURIComponent(index)}/documents`, { ids });
  }

  async flush(
    index: string,
    opts?: { threads?: number },
  ): Promise<{ ok: boolean; meta: SegmentMeta }> {
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/flush`, opts ?? {});
  }

  async compact(
    index: string,
    opts?: { threads?: number },
  ): Promise<{ ok: boolean; meta: SegmentMeta }> {
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/compact`, opts ?? {});
  }

  async search(index: string, query: string, opts?: SimpleSearchOptions): Promise<SearchResponse> {
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/search`, {
      q: query,
      ...opts,
    });
  }

  async searchStructured(index: string, req: SearchRequest): Promise<SearchResponse> {
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/search`, req);
  }

  async msearch(
    index: string,
    requests: MultiSearchItem[],
  ): Promise<{ results: SearchResponse[] }> {
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/msearch`, { requests });
  }
}
