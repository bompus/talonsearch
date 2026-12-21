import type {
  DocInput,
  IndexSchema,
  IndexStatsResponse,
  SearchRequest,
  SearchResponse,
  SegmentMeta,
  SimpleSearchOptions,
} from "./types.ts";

export interface HttpClientOptions {
  /** Base URL of `talonsearchd`, e.g. `http://127.0.0.1:7700`. */
  baseUrl?: string;
  /** Optional Unix Domain Socket path (uses Bun's `fetch({ unix })` when running on Bun). */
  unix?: string;
  /** Optional default headers sent on every request (e.g. `Authorization` behind a proxy). */
  headers?: Record<string, string>;
  /** Optional per-request timeout in milliseconds. */
  timeoutMs?: number;
  /** Optional custom `fetch` implementation. */
  fetch?: typeof fetch;
}

interface BunFetchInit extends RequestInit {
  unix?: string;
}

/**
 * Zero-dependency universal HTTP / Unix Domain Socket client for `talonsearchd`.
 * Works on Bun, Node.js >=22.12, Deno, Cloudflare Workers, and browsers.
 */
export class TalonHttpClient {
  private readonly baseUrl: string;
  private readonly unix: string | undefined;
  private readonly defaultHeaders: Record<string, string> | undefined;
  private readonly timeoutMs: number | undefined;
  private readonly fetchImpl: typeof fetch;

  constructor(options: HttpClientOptions = {}) {
    this.baseUrl = (options.baseUrl ?? "http://127.0.0.1:7700").replace(/\/+$/, "");
    this.unix = options.unix;
    this.defaultHeaders = options.headers;
    this.timeoutMs = options.timeoutMs;
    this.fetchImpl = options.fetch ?? globalThis.fetch;
  }

  private async requestJson<T>(method: string, route: string, body?: unknown): Promise<T> {
    const headers: Record<string, string> = { ...this.defaultHeaders };
    if (body !== undefined) {
      headers["content-type"] = "application/json";
    }
    const init: BunFetchInit = {
      method,
      headers: Object.keys(headers).length > 0 ? headers : undefined,
      body: body !== undefined ? JSON.stringify(body) : undefined,
      signal: this.timeoutMs !== undefined ? AbortSignal.timeout(this.timeoutMs) : undefined,
    };
    if (this.unix) {
      init.unix = this.unix;
    }
    const resp = await this.fetchImpl(`${this.baseUrl}${route}`, init);
    const raw = await resp.text();
    let data: (T & { ok?: boolean; error?: string }) | undefined;
    try {
      data = JSON.parse(raw) as T & { ok?: boolean; error?: string };
    } catch {
      if (!resp.ok) {
        const snippet = raw.trim().slice(0, 200);
        throw new Error(`talonsearch HTTP ${resp.status}: ${snippet || resp.statusText}`);
      }
      throw new Error(`talonsearch HTTP ${resp.status}: expected JSON response`);
    }
    if (!resp.ok) {
      throw new Error(`talonsearch HTTP ${resp.status}: ${data.error ?? resp.statusText}`);
    }
    return data;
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
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/documents`, docs);
  }

  async delete(index: string, id: number): Promise<{ ok: boolean }> {
    return this.requestJson("DELETE", `/indexes/${encodeURIComponent(index)}/documents/${id}`);
  }

  async compact(index: string): Promise<{ ok: boolean; meta: SegmentMeta }> {
    return this.requestJson("POST", `/indexes/${encodeURIComponent(index)}/compact`, {});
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
}
