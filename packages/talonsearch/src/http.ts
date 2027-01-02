import { assertDocId, searchBody, sendBatches, syncFilter } from "./batch.ts";
import { readIds, readIdsJson } from "./ids.ts";
import {
  checkClientOptions,
  checkCompleteOptions,
  checkIdsOptions,
  checkIndexOptions,
  checkIndexRequest,
  checkRequest,
  checkSearchOptions,
} from "./options.ts";
import type {
  AliasResponse,
  AnyDoc,
  CompleteOptions,
  DocId,
  DocInput,
  FieldList,
  IdsOptions,
  IdsQuery,
  IndexesSearchResponse,
  IndexSchema,
  IndexStatsResponse,
  MatchingIds,
  MultiIndexSearchItem,
  MultiSearchItem,
  QueryKind,
  SearchRequest,
  SearchResponse,
  SegmentMeta,
  SimpleSearchOptions,
  SyncOptions,
  SyncReport,
  UpdateReport,
} from "./types.ts";

export type { MultiIndexSearchItem } from "./types.ts";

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

/**
 * Tells the server that the numbers are JavaScript's, so it refuses an ID that may be rounded, also
 * under your own name for the ID, which this client does not know.
 */
const JSON_TYPE = "application/json; numbers=javascript";
const TEXT_DECODER = new TextDecoder();
const MAX_POOLED_BODY_BYTES = 60 * 1024;
/** The most that the server takes in one `documents/get`. */
const MAX_GET_DOCS = 1000;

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
        ? `${method} ${route} HTTP/1.1\r\nHost: localhost\r\nContent-Type: ${JSON_TYPE}\r\nContent-Length: ${bodyLen}\r\n${this.extraHeaderBlock}\r\n${bodyStr}`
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
    checkClientOptions(options);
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
    this.jsonHeaders = { ...options.headers, "content-type": JSON_TYPE };
    this.timeoutMs = options.timeoutMs;
    this.fetchImpl = options.fetch ?? globalThis.fetch;
  }

  private requestJson<T>(method: string, route: string, body?: unknown): Promise<T> {
    return this.requestRaw(method, route, body === undefined ? undefined : JSON.stringify(body));
  }

  private async requestRaw<T>(method: string, route: string, bodyStr?: string): Promise<T> {
    if (this.unixPool && (bodyStr === undefined || bodyStr.length <= MAX_POOLED_BODY_BYTES)) {
      // Not only the end of the route, as an index can be called `search`.
      const canRetry = method === "GET" || /^(\/indexes\/[^/]+)?\/(m?search|complete)$/.test(route);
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

    const headers = bodyStr !== undefined ? this.jsonHeaders : this.getHeaders;
    const resp = await this.fetchOk(method, route, headers, bodyStr);
    try {
      return (await resp.json()) as T;
    } catch {
      throw new TalonHttpError(resp.status, "expected JSON response", "invalid_response");
    }
  }

  private async fetchOk(
    method: string,
    route: string,
    headers: Record<string, string> | undefined,
    bodyStr?: string,
  ): Promise<Response> {
    const init: BunFetchInit = {
      method,
      headers,
      body: bodyStr,
      signal: this.timeoutMs !== undefined ? AbortSignal.timeout(this.timeoutMs) : undefined,
    };
    if (this.unix) {
      init.unix = this.unix;
    }
    const resp = await this.fetchImpl(`${this.baseUrl}${route}`, init);
    if (resp.ok) {
      return resp;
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

  async health(): Promise<{
    ok: boolean;
    version: string;
    git_sha?: string;
    indexes: string[];
    /** Indexes that may be behind the database they follow. Left out when there are none. */
    stale?: string[];
    /** By index, how many rows of its database cannot be documents and are left out. Left out when there are none. */
    skipped_rows?: Record<string, number>;
    /** Indexes of an earlier version that are being built again. Left out when there are none. */
    upgrading?: string[];
    /** Those that this server does not build again, as it only reads, or could not. */
    outdated?: string[];
  }> {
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
    checkIndexOptions("createIndex", opts, ["schema", "jsonl_path", "threads"]);
    return this.requestJson("POST", `/indexes/${encodeURIComponent(name)}`, opts ?? {});
  }

  async deleteIndex(name: string): Promise<{ ok: boolean }> {
    return this.requestJson("DELETE", `/indexes/${encodeURIComponent(name)}`);
  }

  async listAliases(): Promise<Record<string, string>> {
    return (await this.requestJson<{ aliases: Record<string, string> }>("GET", "/aliases")).aliases;
  }

  async setAlias(alias: string, index: string): Promise<AliasResponse> {
    return this.requestJson("PUT", `/aliases/${encodeURIComponent(alias)}`, { index });
  }

  async deleteAlias(alias: string): Promise<{ ok: boolean }> {
    return this.requestJson("DELETE", `/aliases/${encodeURIComponent(alias)}`);
  }

  /** Binds this client to one index, so calls read `products.upsert(rows)`. */
  index<D extends object = DocInput, Id extends DocId = number, L extends FieldList = FieldList>(
    name: string,
  ): TalonIndex<D, Id, L> {
    return new TalonIndex<D, Id, L>(this, name);
  }

  /**
   * Adds or replaces documents: one, many, or any (async) iterable. Large inputs are sent in
   * batches, so an error partway leaves the earlier batches written. Resolves to how many were
   * written.
   */
  async upsert<D extends object = DocInput>(
    index: string,
    docs: D | Iterable<D> | AsyncIterable<D>,
  ): Promise<number> {
    const route = `/indexes/${encodeURIComponent(index)}/documents`;
    let count = 0;
    await sendBatches(docs, async (batch) => {
      count += (await this.requestRaw<{ count: number }>("POST", route, batch)).count;
    });
    return count;
  }

  /**
   * Changes only the fields you pass. Takes an ID and its changes, or documents carrying their
   * ID. IDs that are not stored come back in `missing`.
   */
  async update(index: string, id: DocId, changes: object): Promise<UpdateReport>;
  async update(index: string, docs: object | Iterable<object>): Promise<UpdateReport>;
  async update(
    index: string,
    idOrDocs: DocId | object | Iterable<object>,
    changes?: object,
  ): Promise<UpdateReport> {
    const route = `/indexes/${encodeURIComponent(index)}/documents`;
    if (typeof idOrDocs === "number" || typeof idOrDocs === "string") {
      assertDocId(idOrDocs);
      if (changes === undefined) {
        throw new TypeError("update(index, id, changes) needs the fields to change");
      }
      try {
        const r = await this.requestJson<{ count: number }>(
          "PATCH",
          `${route}/${encodeURIComponent(String(idOrDocs))}`,
          changes,
        );
        return { count: r.count, missing: [] };
      } catch (err) {
        if (err instanceof TalonHttpError && err.code === "document_not_found") {
          return { count: 0, missing: [idOrDocs] };
        }
        throw err;
      }
    }
    const out: UpdateReport = { count: 0, missing: [] };
    await sendBatches(idOrDocs, async (batch) => {
      const r = await this.requestRaw<UpdateReport>("PATCH", route, batch);
      out.count += r.count;
      out.missing.push(...r.missing);
    });
    return out;
  }

  /**
   * Makes the index match `docs` exactly: writes what changed and deletes what is missing.
   * Nothing is deleted unless every document arrives, and an empty input is refused unless
   * `allowEmpty`. Pass `filter` to limit which documents may be deleted.
   */
  async sync<D extends object = DocInput, L extends FieldList = FieldList>(
    index: string,
    docs: Iterable<D> | AsyncIterable<D>,
    opts: SyncOptions<L> = {},
  ): Promise<SyncReport> {
    const base = `/indexes/${encodeURIComponent(index)}/sync`;
    const { sync_id } = await this.requestJson<{ sync_id: string; index?: string }>("POST", base, {
      filter: syncFilter(opts),
    });
    const route = `${base}/${sync_id}`;
    try {
      await sendBatches(docs, (batch) => this.requestRaw("POST", route, batch));
      const { written, unchanged, deleted } = await this.requestJson<SyncReport>(
        "POST",
        `${route}/commit`,
        { allow_empty: opts.allowEmpty ?? false },
      );
      return { written, unchanged, deleted };
    } catch (err) {
      await this.requestJson("DELETE", route).catch(() => {});
      throw err;
    }
  }

  async getDoc<D extends object = DocInput>(index: string, id: DocId): Promise<D | null> {
    assertDocId(id);
    try {
      return await this.requestJson<D>(
        "GET",
        `/indexes/${encodeURIComponent(index)}/documents/${encodeURIComponent(String(id))}`,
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

  /**
   * One entry for each ID, in the same order, and `null` where there is no document. Asks for more
   * than 1,000 documents, or for very large ones, in several requests.
   */
  async getDocs<D extends object = DocInput>(index: string, ids: DocId[]): Promise<(D | null)[]> {
    ids.forEach(assertDocId);
    const docs: (D | null)[] = [];
    let at = 0;
    do {
      docs.push(...(await this.getSomeDocs<D>(index, ids.slice(at, at + MAX_GET_DOCS))));
      at += MAX_GET_DOCS;
    } while (at < ids.length);
    return docs;
  }

  private async getSomeDocs<D>(index: string, ids: DocId[]): Promise<(D | null)[]> {
    const route = `/indexes/${encodeURIComponent(index)}/documents/get`;
    try {
      return (await this.requestJson<{ docs: (D | null)[] }>("POST", route, { ids })).docs;
    } catch (err) {
      if (ids.length < 2 || !(err instanceof TalonHttpError) || err.code !== "answer_too_large") {
        throw err;
      }
      const half = ids.length >> 1;
      const first = await this.getSomeDocs<D>(index, ids.slice(0, half));
      return first.concat(await this.getSomeDocs<D>(index, ids.slice(half)));
    }
  }

  /** Deletes one document or many. IDs that are not stored are ignored. */
  async delete(index: string, ids: DocId | DocId[]): Promise<number> {
    const list = Array.isArray(ids) ? ids : [ids];
    list.forEach(assertDocId);
    const route = `/indexes/${encodeURIComponent(index)}/documents`;
    return (await this.requestJson<{ count: number }>("DELETE", route, { ids: list })).count;
  }

  /**
   * Waits until every write that finished before the call survives a power loss. Without it, a
   * write survives a crash of this program, but a power loss can undo the last few seconds.
   */
  async persist(index: string): Promise<void> {
    await this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/persist`, {});
  }

  async flush(
    index: string,
    opts?: { threads?: number },
  ): Promise<{ ok: boolean; meta: SegmentMeta }> {
    checkIndexOptions("flush", opts, ["threads"]);
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/flush`, opts ?? {});
  }

  async compact(
    index: string,
    opts?: { threads?: number },
  ): Promise<{ ok: boolean; meta: SegmentMeta }> {
    checkIndexOptions("compact", opts, ["threads"]);
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/compact`, opts ?? {});
  }

  async search<D = DocInput, Id extends DocId = number, L extends FieldList = FieldList>(
    index: string,
    query: string,
    opts?: SimpleSearchOptions<L>,
  ): Promise<SearchResponse<D, Id>> {
    checkSearchOptions(opts);
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/search`, {
      q: query,
      ...searchBody(opts ?? {}, "search"),
    });
  }

  async searchStructured<D = DocInput, Id extends DocId = number, L extends FieldList = FieldList>(
    index: string,
    req: SearchRequest<L>,
  ): Promise<SearchResponse<D, Id>> {
    checkRequest(req);
    return this.requestJson(
      "POST",
      `/indexes/${encodeURIComponent(index)}/search`,
      searchBody(req, "search"),
    );
  }

  async msearch<D = DocInput, Id extends DocId = number, L extends FieldList = FieldList>(
    index: string,
    requests: MultiSearchItem<L>[],
  ): Promise<{ results: SearchResponse<D, Id>[] }> {
    const bodies = requests.map((r) => {
      checkRequest(r);
      return searchBody(r, "search");
    });
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/msearch`, {
      requests: bodies,
    });
  }

  /**
   * Runs up to 128 independent searches across different indexes in one HTTP round-trip.
   * Each item names its own `index` alongside normal search fields (`q` or `query`, `filter`,
   * `facets`, `sort`, `limit`, `include_private`, etc.).
   */
  async msearchIndexes<D = AnyDoc, Id extends DocId = DocId>(
    requests: MultiIndexSearchItem[],
  ): Promise<{ results: SearchResponse<D, Id>[] }> {
    const bodies = requests.map((r) => {
      checkIndexRequest(r);
      return searchBody(r, "msearchIndexes");
    });
    return this.requestJson("POST", "/msearch", {
      requests: bodies,
    });
  }

  /**
   * Finds the IDs of all documents that a search matches, for a database that filters, sorts and pages
   * them itself. Takes a search as text or a structured one. They are not ranked: numbers rise.
   */
  async searchIds<Id extends DocId = number, L extends FieldList = FieldList>(
    index: string,
    query: string | IdsQuery,
    opts?: IdsOptions<L>,
  ): Promise<MatchingIds<Id>> {
    checkIdsOptions(opts);
    const search = typeof query === "string" ? { q: query } : { query };
    const resp = await this.fetchOk(
      "POST",
      `/indexes/${encodeURIComponent(index)}/ids`,
      { ...this.jsonHeaders, accept: "application/octet-stream" },
      JSON.stringify({ ...search, ...searchBody(opts ?? {}, "searchIds") }),
    );
    // Text IDs and scored IDs come as JSON; unscored numeric IDs come packed.
    const isPacked = resp.headers.get("content-type") === "application/octet-stream";
    const isNumeric = resp.headers.get("x-talonsearch-id-type") === "number";
    return isPacked
      ? readIds<Id>(await resp.arrayBuffer())
      : readIdsJson<Id>(await resp.json(), isNumeric);
  }

  /**
   * Completes the last word of a search while someone types it: `annual le` to `annual leave`.
   * Returns whole searches, the best first.
   */
  async complete<L extends FieldList = FieldList>(
    index: string,
    query: string,
    opts?: CompleteOptions<L>,
  ): Promise<string[]> {
    checkCompleteOptions(opts);
    const route = `/indexes/${encodeURIComponent(index)}/complete`;
    const body = { q: query, ...searchBody(opts ?? {}, "complete") };
    return (await this.requestJson<{ completions: string[] }>("POST", route, body)).completions;
  }

  /**
   * Searches several indexes as if they were one, for example one for each year. Takes a search as text or
   * a structured one. Each hit says which `index` it is from. A filter holds in all of them.
   */
  async searchIndexes<D = DocInput, Id extends DocId = number>(
    indexes: readonly string[],
    query: string | QueryKind,
    opts?: SimpleSearchOptions,
  ): Promise<IndexesSearchResponse<D, Id>> {
    checkSearchOptions(opts);
    const search = typeof query === "string" ? { q: query } : { query };
    return this.requestJson("POST", "/search", {
      indexes,
      ...search,
      ...searchBody(opts ?? {}, "search"),
    });
  }

  /** Completes the last word of a search from several indexes. See `complete`. */
  async completeIndexes(
    indexes: readonly string[],
    query: string,
    opts?: CompleteOptions,
  ): Promise<string[]> {
    checkCompleteOptions(opts);
    const body = { indexes, q: query, ...searchBody(opts ?? {}, "complete") };
    return (await this.requestJson<{ completions: string[] }>("POST", "/complete", body))
      .completions;
  }
}

/**
 * One index on a `TalonHttpClient`, typed by your document, its ID and the list of its fields. Create it
 * with `client.index(name)`.
 */
export class TalonIndex<
  D extends object = DocInput,
  Id extends DocId = number,
  L extends FieldList = FieldList,
> {
  readonly client: TalonHttpClient;
  readonly name: string;

  constructor(client: TalonHttpClient, name: string) {
    this.client = client;
    this.name = name;
  }

  /** Adds or replaces documents: one, many, or any (async) iterable. */
  upsert(docs: D | Iterable<D> | AsyncIterable<D>): Promise<number> {
    return this.client.upsert(this.name, docs);
  }

  /** Changes only the fields you pass, by ID or as documents carrying their ID. */
  update(id: Id, changes: Partial<D>): Promise<UpdateReport>;
  update(docs: Partial<D> | Iterable<Partial<D>>): Promise<UpdateReport>;
  update(
    idOrDocs: Id | Partial<D> | Iterable<Partial<D>>,
    changes?: Partial<D>,
  ): Promise<UpdateReport> {
    return typeof idOrDocs === "object"
      ? this.client.update(this.name, idOrDocs)
      : this.client.update(this.name, idOrDocs, changes as object);
  }

  /** Makes the index match `docs` exactly. See `TalonHttpClient.sync`. */
  sync(docs: Iterable<D> | AsyncIterable<D>, opts?: SyncOptions<L>): Promise<SyncReport> {
    return this.client.sync(this.name, docs, opts);
  }

  delete(ids: Id | Id[]): Promise<number> {
    return this.client.delete(this.name, ids);
  }

  /** Waits until every write that finished before the call survives a power loss. */
  persist(): Promise<void> {
    return this.client.persist(this.name);
  }

  getDoc(id: Id): Promise<D | null> {
    return this.client.getDoc<D>(this.name, id);
  }

  getDocs(ids: Id[]): Promise<(D | null)[]> {
    return this.client.getDocs<D>(this.name, ids);
  }

  search(query: string, opts?: SimpleSearchOptions<L>): Promise<SearchResponse<D, Id>> {
    return this.client.search<D, Id, L>(this.name, query, opts);
  }

  searchStructured(req: SearchRequest<L>): Promise<SearchResponse<D, Id>> {
    return this.client.searchStructured<D, Id, L>(this.name, req);
  }

  msearch(requests: MultiSearchItem<L>[]): Promise<{ results: SearchResponse<D, Id>[] }> {
    return this.client.msearch<D, Id, L>(this.name, requests);
  }

  /** Finds the IDs of all documents that a search matches. See `TalonHttpClient.searchIds`. */
  searchIds(query: string | IdsQuery, opts?: IdsOptions<L>): Promise<MatchingIds<Id>> {
    return this.client.searchIds<Id, L>(this.name, query, opts);
  }

  /** Completes the last word of a search while someone types it. See `TalonHttpClient.complete`. */
  complete(query: string, opts?: CompleteOptions<L>): Promise<string[]> {
    return this.client.complete(this.name, query, opts);
  }

  stats(): Promise<IndexStatsResponse> {
    return this.client.stats(this.name);
  }
}
