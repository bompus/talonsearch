import type {
  DocInput,
  IndexSchema,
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
  /** Optional custom `fetch` implementation. */
  fetch?: typeof fetch;
}

interface BunFetchInit extends RequestInit {
  unix?: string;
}

/**
 * Zero-dependency universal HTTP / Unix Domain Socket client for `talonsearchd`.
 * Works on Bun, Node.js 22.12+, Deno, Cloudflare Workers, and browsers.
 */
export class TalonHttpClient {
  private readonly baseUrl: string;
  private readonly unix: string | undefined;
  private readonly fetchImpl: typeof fetch;

  constructor(options: HttpClientOptions = {}) {
    this.baseUrl = (options.baseUrl ?? "http://127.0.0.1:7700").replace(/\/+$/, "");
    this.unix = options.unix;
    this.fetchImpl = options.fetch ?? globalThis.fetch;
  }

  private async requestJson<T>(method: string, route: string, body?: unknown): Promise<T> {
    const init: BunFetchInit = {
      method,
      headers: body !== undefined ? { "content-type": "application/json" } : undefined,
      body: body !== undefined ? JSON.stringify(body) : undefined,
    };
    if (this.unix) {
      init.unix = this.unix;
    }
    const resp = await this.fetchImpl(`${this.baseUrl}${route}`, init);
    const data = (await resp.json()) as T & { ok?: boolean; error?: string };
    if (!resp.ok) {
      throw new Error(`talonsearch HTTP ${resp.status}: ${data.error ?? resp.statusText}`);
    }
    return data;
  }

  async health(): Promise<{ ok: boolean; version: string; indexes: string[] }> {
    return this.requestJson("GET", "/health");
  }

  async createIndex(
    name: string,
    opts?: { schema?: IndexSchema; jsonl_path?: string; threads?: number },
  ): Promise<{ ok: boolean; meta: SegmentMeta }> {
    return this.requestJson("POST", `/indexes/${encodeURIComponent(name)}`, opts ?? {});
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
