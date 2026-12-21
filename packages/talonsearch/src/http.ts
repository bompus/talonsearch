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
  private readonly getHeaders: Record<string, string> | undefined;
  private readonly jsonHeaders: Record<string, string>;
  private readonly timeoutMs: number | undefined;
  private readonly fetchImpl: typeof fetch;

  constructor(options: HttpClientOptions = {}) {
    if (
      options.unix &&
      !options.fetch &&
      typeof (globalThis as { Bun?: unknown }).Bun === "undefined"
    ) {
      throw new Error(
        "TalonHttpClient `unix` socket transport requires Bun (or a custom `fetch` implementation). On Node.js, use TCP `baseUrl` or `talonsearch/native` (`openReadOnlyLive`).",
      );
    }
    this.baseUrl = (options.baseUrl ?? "http://127.0.0.1:7700").replace(/\/+$/, "");
    this.unix = options.unix;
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
    const init: BunFetchInit = {
      method,
      headers: hasBody ? this.jsonHeaders : this.getHeaders,
      body: hasBody ? JSON.stringify(body) : undefined,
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

  async health(): Promise<{ ok: boolean; version: string; indexes: string[] }> {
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
