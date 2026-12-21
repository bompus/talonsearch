import { TalonHttpError, type TalonHttpClient } from "./http.ts";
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

class BadRequestError extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.code = code;
  }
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
        throw new BadRequestError(
          "unsupported_structured_search",
          "configured TalonSearch backend does not support structured search",
        );
      }
      return backend.searchStructured(req);
    },
  };
}

function parseStrictUintParam(name: string, raw: string | null): number | undefined {
  if (raw === null || raw === "") {
    return undefined;
  }
  const n = Number(raw);
  if (!Number.isInteger(n) || n < 0 || n > 0xffff_ffff) {
    throw new BadRequestError(
      "invalid_filter",
      `invalid \`${name}\` query parameter "${raw}": expected non-negative 32-bit integer`,
    );
  }
  return n;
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
  if (raw === undefined || raw === null || raw === "") {
    return Math.min(defaultLimit, maxLimit);
  }
  const n = typeof raw === "number" ? raw : typeof raw === "string" ? Number(raw) : Number.NaN;
  if (!Number.isFinite(n)) {
    throw new BadRequestError("invalid_limit", "invalid `limit`: expected finite number");
  }
  if (n < 1) {
    return Math.min(defaultLimit, maxLimit);
  }
  return Math.min(Math.floor(n), maxLimit);
}

function parseStrictFilterObject(raw: unknown): FilterSpec {
  if (raw === undefined || raw === null) {
    return {};
  }
  if (typeof raw !== "object" || Array.isArray(raw)) {
    throw new BadRequestError("invalid_filter", "`filter` must be a JSON object");
  }
  const obj = raw as Record<string, unknown>;
  const out: FilterSpec = {};
  for (const key of ["tenant_id", "year_min", "year_max"] as const) {
    const val = obj[key];
    if (val === undefined || val === null) {
      continue;
    }
    if (typeof val !== "number" || !Number.isInteger(val) || val < 0 || val > 0xffff_ffff) {
      throw new BadRequestError(
        "invalid_filter",
        `filter.${key} must be a non-negative 32-bit integer`,
      );
    }
    out[key] = val;
  }
  for (const key of ["status", "category"] as const) {
    const val = obj[key];
    if (val === undefined || val === null) {
      continue;
    }
    if (typeof val !== "string") {
      throw new BadRequestError("invalid_filter", `filter.${key} must be a string`);
    }
    if (val.length > 0) {
      out[key] = val;
    }
  }
  return out;
}

function mergeFilter(base: FilterSpec, override?: FilterSpec): FilterSpec {
  if (!override) {
    return base;
  }
  return {
    tenant_id: override.tenant_id ?? base.tenant_id,
    status: override.status ?? base.status,
    category: override.category ?? base.category,
    year_min: override.year_min ?? base.year_min,
    year_max: override.year_max ?? base.year_max,
  };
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
        {
          ok: false,
          code: "method_not_allowed",
          error: `method ${method} not allowed; use GET ?q=... or POST JSON`,
        },
        corsOrigin,
        { allow: "GET, POST, OPTIONS" },
      );
    }

    try {
      let simpleQuery: string | undefined;
      let structuredReq: SearchRequest | undefined;
      let filter: FilterSpec;
      let limit: number;
      let needExactTotal: boolean;
      let needFacets: boolean;
      let enableProximityBoost: boolean;
      let highlightBody: boolean;

      if (method === "GET") {
        const params = new URL(req.url, "http://localhost").searchParams;
        const q = (params.get("q") ?? params.get("query"))?.trim() ?? "";
        if (!q) {
          throw new BadRequestError(
            "missing_query",
            "missing required query parameter `q` (example: ?q=family+leave&limit=20)",
          );
        }
        simpleQuery = q;
        limit = clampLimit(params.get("limit"), defaultLimit, maxLimit);
        filter = {
          tenant_id: parseStrictUintParam("tenant_id", params.get("tenant_id")),
          status: params.get("status") || undefined,
          category: params.get("category") || undefined,
          year_min: parseStrictUintParam("year_min", params.get("year_min")),
          year_max: parseStrictUintParam("year_max", params.get("year_max")),
        };
        needExactTotal = parseBoolParam(
          params.get("need_exact_total") ?? params.get("exact_total"),
          false,
        );
        needFacets = parseBoolParam(params.get("need_facets") ?? params.get("facets"), false);
        enableProximityBoost = parseBoolParam(
          params.get("enable_proximity_boost") ?? params.get("proximity"),
          true,
        );
        highlightBody = parseBoolParam(
          params.get("highlight_body") ?? params.get("snippets"),
          false,
        );
      } else {
        const contentLen = Number(req.headers.get("content-length") ?? "0");
        if (Number.isFinite(contentLen) && contentLen > maxBodyBytes) {
          return jsonResponse(
            413,
            {
              ok: false,
              code: "payload_too_large",
              error: `request body exceeds maxBodyBytes (${maxBodyBytes})`,
            },
            corsOrigin,
          );
        }
        const rawText = await req.text();
        if (new TextEncoder().encode(rawText).byteLength > maxBodyBytes) {
          return jsonResponse(
            413,
            {
              ok: false,
              code: "payload_too_large",
              error: `request body exceeds maxBodyBytes (${maxBodyBytes})`,
            },
            corsOrigin,
          );
        }
        let parsed: unknown;
        try {
          parsed = JSON.parse(rawText);
        } catch {
          throw new BadRequestError("invalid_json", "invalid JSON body");
        }
        if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
          throw new BadRequestError("invalid_json", "JSON body must be an object");
        }
        const body = parsed as Record<string, unknown>;
        limit = clampLimit(body["limit"], defaultLimit, maxLimit);
        filter = parseStrictFilterObject(body["filter"]);
        needExactTotal = body["need_exact_total"] === true;
        needFacets = body["need_facets"] === true;
        enableProximityBoost = body["enable_proximity_boost"] !== false;
        highlightBody = body["highlight_body"] === true;

        const textQ =
          typeof body["q"] === "string"
            ? body["q"]
            : typeof body["query"] === "string"
              ? body["query"]
              : undefined;
        if (textQ !== undefined) {
          const q = textQ.trim();
          if (!q) {
            throw new BadRequestError(
              "missing_query",
              "query field `q` must be a non-empty string",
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
          throw new BadRequestError(
            "missing_query",
            'POST body must include either `"q": "<query>"` or `"query": { "kind": "terms"|"phrase"|"infix"|"fuzzy", ... }`',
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

      const result =
        structuredReq !== undefined
          ? await resolved.searchStructured({ ...structuredReq, filter, limit })
          : await resolved.search(simpleQuery ?? "", {
              limit,
              filter,
              need_exact_total: needExactTotal,
              need_facets: needFacets,
              enable_proximity_boost: enableProximityBoost,
              highlight_body: highlightBody,
            });
      return jsonResponse(200, result, corsOrigin);
    } catch (err) {
      if (err instanceof BadRequestError) {
        return jsonResponse(400, { ok: false, code: err.code, error: err.message }, corsOrigin);
      }
      if (err instanceof TalonHttpError && err.status >= 400 && err.status < 500) {
        return jsonResponse(
          err.status,
          { ok: false, code: err.code ?? "bad_request", error: err.detail },
          corsOrigin,
        );
      }
      return jsonResponse(
        500,
        { ok: false, code: "internal_error", error: "search backend request failed" },
        corsOrigin,
      );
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
  const corsOrigin = options.corsOrigin;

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
          makeHeaders(corsOrigin, { "content-type": "application/json; charset=utf-8" }).forEach(
            (value, key) => {
              res.setHeader(key, value);
            },
          );
          res.end(
            JSON.stringify({
              ok: false,
              code: "payload_too_large",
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
