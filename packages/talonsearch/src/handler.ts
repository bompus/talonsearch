import type { TalonHttpClient } from "./http.ts";
import type { FilterSpec, SearchRequest, SearchResponse, SimpleSearchOptions } from "./types.ts";

/** Direct search backend satisfied natively by `TalonNativeIndex` (embedded or `openReadOnlyLive`). */
export interface TalonDirectBackend {
  search(query: string, opts?: SimpleSearchOptions): SearchResponse | Promise<SearchResponse>;
  searchStructured?(request: SearchRequest): SearchResponse | Promise<SearchResponse>;
}

/** Remote `talonsearchd` HTTP backend binding a `TalonHttpClient` to one index name. */
export interface TalonHttpBackend {
  client: TalonHttpClient;
  index: string;
}

export type TalonHandlerBackend = TalonDirectBackend | TalonHttpBackend;

export interface TalonAuthorizeInput {
  query?: string;
  request?: SearchRequest;
  filter: FilterSpec;
  limit: number;
}

export type TalonAuthorizeResult =
  | Response
  | FilterSpec
  | { filter?: FilterSpec; limit?: number }
  | undefined
  | void;

export interface TalonHandlerOptions {
  /** Maximum `limit` accepted from callers (default `100`). */
  maxLimit?: number;
  /** Default `limit` when omitted by callers (default `20`). */
  defaultLimit?: number;
  /** Maximum POST JSON body size in bytes (default `65536`). */
  maxBodyBytes?: number;
  /** Optional `Access-Control-Allow-Origin` header value; also enables `OPTIONS` preflight. */
  corsOrigin?: string;
  /**
   * Server-side auth / multi-tenant ACL hook. Return a `Response` to reject (e.g. 401/403),
   * or return a `FilterSpec` / `{ filter, limit }` whose fields override any client-supplied values.
   */
  authorize?: (
    req: Request,
    ctx: TalonAuthorizeInput,
  ) => TalonAuthorizeResult | Promise<TalonAuthorizeResult>;
}

/** Minimal structural type matching `node:http.IncomingMessage` with zero `@types/node` coupling. */
export interface NodeIncomingMessageLike {
  method?: string;
  url?: string;
  headers: Record<string, string | string[] | undefined>;
  [Symbol.asyncIterator](): AsyncIterator<Uint8Array | string>;
}

/** Minimal structural type matching `node:http.ServerResponse` with zero `@types/node` coupling. */
export interface NodeServerResponseLike {
  statusCode: number;
  setHeader(name: string, value: string): unknown;
  end(chunk?: string | Uint8Array): unknown;
}

interface ResolvedBackend {
  search(query: string, opts: SimpleSearchOptions): Promise<SearchResponse>;
  searchStructured(request: SearchRequest): Promise<SearchResponse>;
}

function resolveBackend(backend: TalonHandlerBackend): ResolvedBackend {
  if ("client" in backend) {
    return {
      search: (q, opts) => backend.client.search(backend.index, q, opts),
      searchStructured: (req) => backend.client.searchStructured(backend.index, req),
    };
  }
  return {
    search: async (q, opts) => backend.search(q, opts),
    searchStructured: async (req) => {
      if (!backend.searchStructured) {
        throw new Error("configured TalonSearch backend does not support structured search");
      }
      return backend.searchStructured(req);
    },
  };
}

function parseOptionalUint(raw: string | null): number | undefined {
  if (raw === null || raw === "") {
    return undefined;
  }
  const n = Number(raw);
  return Number.isInteger(n) && n >= 0 ? n : undefined;
}

function parseBoolParam(raw: string | null, defaultValue: boolean): boolean {
  if (raw === null || raw === "") {
    return defaultValue;
  }
  const lower = raw.toLowerCase();
  if (lower === "1" || lower === "true") {
    return true;
  }
  if (lower === "0" || lower === "false") {
    return false;
  }
  return defaultValue;
}

function clampLimit(raw: unknown, defaultLimit: number, maxLimit: number): number {
  const n = typeof raw === "number" ? raw : typeof raw === "string" ? Number(raw) : defaultLimit;
  if (!Number.isFinite(n) || n < 1) {
    return Math.min(defaultLimit, maxLimit);
  }
  return Math.min(Math.floor(n), maxLimit);
}

function mergeFilter(base: FilterSpec, override?: FilterSpec): FilterSpec {
  if (!override) {
    return base;
  }
  const merged: FilterSpec = { ...base };
  if (override.tenant_id !== undefined) {
    merged.tenant_id = override.tenant_id;
  }
  if (override.status !== undefined) {
    merged.status = override.status;
  }
  if (override.category !== undefined) {
    merged.category = override.category;
  }
  if (override.year_min !== undefined) {
    merged.year_min = override.year_min;
  }
  if (override.year_max !== undefined) {
    merged.year_max = override.year_max;
  }
  return merged;
}

function sanitizeFilter(raw: unknown): FilterSpec {
  if (!raw || typeof raw !== "object") {
    return {};
  }
  const obj = raw as Record<string, unknown>;
  const out: FilterSpec = {};
  if (
    typeof obj["tenant_id"] === "number" &&
    Number.isInteger(obj["tenant_id"]) &&
    obj["tenant_id"] >= 0
  ) {
    out.tenant_id = obj["tenant_id"];
  }
  if (typeof obj["status"] === "string" && obj["status"].length > 0) {
    out.status = obj["status"];
  }
  if (typeof obj["category"] === "string" && obj["category"].length > 0) {
    out.category = obj["category"];
  }
  if (
    typeof obj["year_min"] === "number" &&
    Number.isInteger(obj["year_min"]) &&
    obj["year_min"] >= 0
  ) {
    out.year_min = obj["year_min"];
  }
  if (
    typeof obj["year_max"] === "number" &&
    Number.isInteger(obj["year_max"]) &&
    obj["year_max"] >= 0
  ) {
    out.year_max = obj["year_max"];
  }
  return out;
}

function makeHeaders(corsOrigin?: string, extra?: Record<string, string>): Headers {
  const headers = new Headers(extra);
  if (corsOrigin) {
    headers.set("access-control-allow-origin", corsOrigin);
    headers.set("access-control-allow-methods", "GET, POST, OPTIONS");
    headers.set("access-control-allow-headers", "content-type, authorization");
  }
  return headers;
}

function jsonResponse(
  status: number,
  payload: unknown,
  corsOrigin?: string,
  extra?: Record<string, string>,
): Response {
  const headers = makeHeaders(corsOrigin, {
    "content-type": "application/json; charset=utf-8",
    ...extra,
  });
  return new Response(JSON.stringify(payload), { status, headers });
}

function isFilterOverrideWrapper(
  value: Exclude<TalonAuthorizeResult, Response | undefined | void>,
): value is { filter?: FilterSpec; limit?: number } {
  return "filter" in value || "limit" in value;
}

/**
 * Creates a zero-dependency standard Web Fetch search handler `(req: Request) => Promise<Response>`.
 *
 * Works natively with Hono, Elysia, `Bun.serve`, Deno, Cloudflare Workers, Next.js App Router,
 * SvelteKit, Remix / React Router, Astro, and Nitro.
 */
export function createTalonHandler(
  backend: TalonHandlerBackend,
  options: TalonHandlerOptions = {},
): (req: Request) => Promise<Response> {
  const resolved = resolveBackend(backend);
  const maxLimit = Math.max(1, Math.floor(options.maxLimit ?? 100));
  const defaultLimit = clampLimit(options.defaultLimit ?? 20, 20, maxLimit);
  const maxBodyBytes = Math.max(1024, Math.floor(options.maxBodyBytes ?? 65_536));
  const corsOrigin = options.corsOrigin;

  return async (req: Request): Promise<Response> => {
    const method = req.method.toUpperCase();
    if (method === "OPTIONS") {
      return new Response(null, { status: 204, headers: makeHeaders(corsOrigin) });
    }
    if (method !== "GET" && method !== "POST") {
      return jsonResponse(
        405,
        { ok: false, error: `method ${method} not allowed; use GET ?q=... or POST JSON` },
        corsOrigin,
        { allow: "GET, POST, OPTIONS" },
      );
    }

    let simpleQuery: string | undefined;
    let structuredReq: SearchRequest | undefined;
    let filter: FilterSpec;
    let limit: number;
    let needExactTotal: boolean;
    let needFacets: boolean;
    let enableProximityBoost: boolean;

    if (method === "GET") {
      const url = new URL(req.url, "http://localhost");
      const q = url.searchParams.get("q")?.trim() ?? "";
      if (!q) {
        return jsonResponse(
          400,
          {
            ok: false,
            error: "missing required query parameter `q` (example: ?q=family+leave&limit=20)",
          },
          corsOrigin,
        );
      }
      simpleQuery = q;
      limit = clampLimit(url.searchParams.get("limit"), defaultLimit, maxLimit);
      filter = {
        tenant_id: parseOptionalUint(url.searchParams.get("tenant_id")),
        status: url.searchParams.get("status") || undefined,
        category: url.searchParams.get("category") || undefined,
        year_min: parseOptionalUint(url.searchParams.get("year_min")),
        year_max: parseOptionalUint(url.searchParams.get("year_max")),
      };
      needExactTotal = parseBoolParam(url.searchParams.get("exact_total"), false);
      needFacets = parseBoolParam(url.searchParams.get("facets"), false);
      enableProximityBoost = parseBoolParam(url.searchParams.get("proximity"), true);
    } else {
      const contentLen = Number(req.headers.get("content-length") ?? "0");
      if (Number.isFinite(contentLen) && contentLen > maxBodyBytes) {
        return jsonResponse(
          413,
          { ok: false, error: `request body exceeds maxBodyBytes (${maxBodyBytes})` },
          corsOrigin,
        );
      }
      const rawText = await req.text();
      if (new TextEncoder().encode(rawText).byteLength > maxBodyBytes) {
        return jsonResponse(
          413,
          { ok: false, error: `request body exceeds maxBodyBytes (${maxBodyBytes})` },
          corsOrigin,
        );
      }
      let parsed: unknown;
      try {
        parsed = JSON.parse(rawText);
      } catch {
        return jsonResponse(400, { ok: false, error: "invalid JSON body" }, corsOrigin);
      }
      if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
        return jsonResponse(400, { ok: false, error: "JSON body must be an object" }, corsOrigin);
      }
      const body = parsed as Record<string, unknown>;
      limit = clampLimit(body["limit"], defaultLimit, maxLimit);
      filter = sanitizeFilter(body["filter"]);
      needExactTotal = body["need_exact_total"] === true;
      needFacets = body["need_facets"] === true;
      enableProximityBoost = body["enable_proximity_boost"] !== false;

      if (typeof body["q"] === "string") {
        const q = body["q"].trim();
        if (!q) {
          return jsonResponse(
            400,
            { ok: false, error: "query field `q` must be a non-empty string" },
            corsOrigin,
          );
        }
        simpleQuery = q;
      } else if (
        body["query"] &&
        typeof body["query"] === "object" &&
        !Array.isArray(body["query"])
      ) {
        structuredReq = {
          query: body["query"] as SearchRequest["query"],
          filter,
          limit,
          need_exact_total: needExactTotal,
          need_facets: needFacets,
          enable_proximity_boost: enableProximityBoost,
        };
      } else {
        return jsonResponse(
          400,
          {
            ok: false,
            error:
              'POST body must include either `"q": "<query>"` or `"query": { "kind": "terms"|"phrase"|"infix"|"fuzzy", ... }`',
          },
          corsOrigin,
        );
      }
    }

    if (options.authorize) {
      const decision = await options.authorize(req, {
        query: simpleQuery,
        request: structuredReq,
        filter,
        limit,
      });
      if (decision instanceof Response) {
        return decision;
      }
      if (decision) {
        if (isFilterOverrideWrapper(decision)) {
          filter = mergeFilter(filter, decision.filter);
          if (decision.limit !== undefined) {
            limit = clampLimit(decision.limit, defaultLimit, maxLimit);
          }
        } else {
          filter = mergeFilter(filter, decision);
        }
      }
    }

    try {
      const result =
        structuredReq !== undefined
          ? await resolved.searchStructured({ ...structuredReq, filter, limit })
          : await resolved.search(simpleQuery ?? "", {
              limit,
              filter,
              need_exact_total: needExactTotal,
              need_facets: needFacets,
              enable_proximity_boost: enableProximityBoost,
            });
      return jsonResponse(200, result, corsOrigin);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      return jsonResponse(500, { ok: false, error: message }, corsOrigin);
    }
  };
}

/**
 * Thin Node.js HTTP wrapper around `createTalonHandler` for Express, Fastify, Koa, and `node:http`.
 */
export function createTalonNodeHandler(
  backend: TalonHandlerBackend,
  options: TalonHandlerOptions = {},
): (req: NodeIncomingMessageLike, res: NodeServerResponseLike) => Promise<void> {
  const webHandler = createTalonHandler(backend, options);
  const maxBodyBytes = Math.max(1024, Math.floor(options.maxBodyBytes ?? 65_536));

  return async (req: NodeIncomingMessageLike, res: NodeServerResponseLike): Promise<void> => {
    const method = (req.method ?? "GET").toUpperCase();
    const host =
      (Array.isArray(req.headers["host"]) ? req.headers["host"][0] : req.headers["host"]) ??
      "localhost";
    const url = `http://${host}${req.url ?? "/"}`;

    const headers = new Headers();
    for (const [k, v] of Object.entries(req.headers)) {
      if (typeof v === "string") {
        headers.set(k, v);
      } else if (Array.isArray(v)) {
        headers.set(k, v.join(", "));
      }
    }

    let body: Uint8Array<ArrayBuffer> | undefined;
    if (method !== "GET" && method !== "HEAD" && method !== "OPTIONS") {
      const chunks: Uint8Array[] = [];
      let total = 0;
      const encoder = new TextEncoder();
      for await (const chunk of req) {
        const bytes = typeof chunk === "string" ? encoder.encode(chunk) : chunk;
        total += bytes.byteLength;
        if (total > maxBodyBytes) {
          res.statusCode = 413;
          res.setHeader("content-type", "application/json; charset=utf-8");
          res.end(
            JSON.stringify({
              ok: false,
              error: `request body exceeds maxBodyBytes (${maxBodyBytes})`,
            }),
          );
          return;
        }
        chunks.push(bytes);
      }
      body = new Uint8Array(total);
      let off = 0;
      for (const c of chunks) {
        body.set(c, off);
        off += c.byteLength;
      }
    }

    const webReq = new Request(url, { method, headers, body });
    const webRes = await webHandler(webReq);
    res.statusCode = webRes.status;
    webRes.headers.forEach((value, key) => {
      res.setHeader(key, value);
    });
    const outBytes = new Uint8Array(await webRes.arrayBuffer());
    res.end(outBytes);
  };
}
