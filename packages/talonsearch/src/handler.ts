import { lacksValue, missingTenant } from "./batch.ts";
import { TalonHttpError, type TalonHttpClient } from "./http.ts";
import { checkHandlerOptions, isPlainObject } from "./options.ts";
import type {
  AnyDoc,
  DocId,
  FilterSpec,
  SearchRequest,
  SearchResponse,
  SimpleSearchOptions,
} from "./types.ts";

type AnySearchResponse = SearchResponse<object, DocId>;

/** Direct search backend satisfied natively by `TalonNativeIndex` (embedded or `openReadOnlyLive`). */
export interface TalonDirectBackend {
  search(query: string, opts?: SimpleSearchOptions): AnySearchResponse | Promise<AnySearchResponse>;
  searchStructured?(request: SearchRequest): AnySearchResponse | Promise<AnySearchResponse>;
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
  | AnyDoc
  | { filter?: FilterSpec | AnyDoc; limit?: number };

export interface TalonHandlerOptions {
  /** Maximum `limit` accepted from callers (default `100`). */
  maxLimit?: number;
  /** Default `limit` when omitted by callers (default `20`). */
  defaultLimit?: number;
  /**
   * Your own field names that callers may filter on, for indexes created with `fields`. Callers
   * can always use the engine's names (`tenant_id`, `status`, ...).
   */
  filterFields?: string[];
  /** Maximum POST JSON body size in bytes (default `65536`). */
  maxBodyBytes?: number;
  /** Optional `Access-Control-Allow-Origin` header value; also enables `OPTIONS` preflight. */
  corsOrigin?: string;
  /**
   * Allow callers to request full stored documents via `include_docs=true` (default `false` so
   * public search endpoints never accidentally expose full stored document bodies).
   */
  allowIncludeDocs?: boolean;
  /**
   * Server-side auth / multi-tenant ACL hook. Return a `Response` to reject (e.g. 401/403),
   * or return a filter / `{ filter, limit }` whose fields override any client-supplied values. Your
   * own field names work here too. Returning nothing, or a field that is `undefined` or `null`, is
   * an error, so a missing session value cannot turn into an unfiltered search. Return `{}` to add
   * no filter.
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
  search(query: string, opts: SimpleSearchOptions): Promise<AnySearchResponse>;
  searchStructured(request: SearchRequest): Promise<AnySearchResponse>;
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
  // `Number` also reads blanks, as 0, and forms such as 0x7.
  const n = /^\d+$/.test(raw) ? Number(raw) : NaN;
  if (!(n <= 0xffff_ffff)) {
    throw new BadRequestError(
      "invalid_filter",
      `invalid \`${name}\` query parameter "${raw}": expected non-negative 32-bit integer`,
    );
  }
  return n;
}

/** A filter in the query string. With two values for one, the caller could mean either. */
function filterParam(params: URLSearchParams, key: string): string | null {
  if (params.getAll(key).length > 1) {
    throw new BadRequestError("invalid_filter", `query parameter \`${key}\` is repeated`);
  }
  return params.get(key);
}

function filterFromParams(params: URLSearchParams, filterFields: ReadonlySet<string>): FilterSpec {
  // No prototype, so that a field called `__proto__` is one like the others.
  const out = Object.create(null) as FilterSpec & AnyDoc;
  for (const key of ["tenant_id", "year_min", "year_max"] as const) {
    const raw = filterParam(params, key);
    if (key === "tenant_id" && raw?.trim() === "") {
      throw new BadRequestError("invalid_filter", missingTenant(key));
    }
    const n = parseStrictUintParam(key, raw);
    if (n !== undefined) {
      out[key] = n;
    }
  }
  for (const key of ["status", "category"] as const) {
    const raw = filterParam(params, key);
    if (raw) {
      out[key] = raw;
    }
  }
  for (const key of filterFields) {
    if (!ALLOWED_GET_PARAMS.has(key) && params.has(key)) {
      // The backend knows whether this is the tenant. It refuses one that is undefined.
      out[key] = filterParam(params, key) || undefined;
    }
  }
  return out;
}

function parseBoolParam(name: string, raw: string | null, defaultValue: boolean): boolean {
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
  throw new BadRequestError(
    "invalid_param",
    `invalid \`${name}\` query parameter "${raw}": expected true|false|1|0`,
  );
}

function clampLimit(raw: unknown, defaultLimit: number, maxLimit: number): number {
  if (raw === undefined || raw === null || raw === "") {
    return Math.min(defaultLimit, maxLimit);
  }
  const n = typeof raw === "number" ? raw : typeof raw === "string" ? Number(raw) : Number.NaN;
  if (!Number.isFinite(n) || !Number.isInteger(n) || n < 1) {
    throw new BadRequestError("invalid_limit", "invalid `limit`: expected integer >= 1");
  }
  return Math.min(n, maxLimit);
}

function clampOffset(raw: unknown): number {
  if (raw === undefined || raw === null || raw === "") {
    return 0;
  }
  const n = typeof raw === "number" ? raw : typeof raw === "string" ? Number(raw) : Number.NaN;
  if (!Number.isFinite(n) || !Number.isInteger(n) || n < 0 || n > 10_000) {
    throw new BadRequestError("invalid_offset", "invalid `offset`: expected integer in 0..=10000");
  }
  return n;
}

const ALLOWED_FILTER_KEYS = new Set([
  "tenant_id",
  "tenant_ids",
  "status",
  "statuses",
  "exclude_statuses",
  "category",
  "categories",
  "exclude_categories",
  "year_min",
  "year_max",
]);
const ALLOWED_GET_PARAMS = new Set([
  "q",
  "query",
  "limit",
  "offset",
  "tenant_id",
  "status",
  "category",
  "year_min",
  "year_max",
  "sort_by",
  "exact_total",
  "need_exact_total",
  "facets",
  "need_facets",
  "proximity",
  "enable_proximity_boost",
  "highlight_body",
  "snippets",
  "highlight_pre",
  "highlight_post",
  "snippet_chars",
  "w_title",
  "w_code",
  "w_body",
  "include_docs",
  "explain",
]);
const ALLOWED_POST_KEYS = new Set([
  "q",
  "query",
  "limit",
  "offset",
  "filter",
  "exclude_terms",
  "field_weights",
  "sort_by",
  "need_exact_total",
  "need_facets",
  "enable_proximity_boost",
  "highlight_body",
  "include_docs",
  "highlight_pre",
  "highlight_post",
  "snippet_chars",
  "explain",
]);
const ALLOWED_QUERY_KINDS = new Set([
  "terms",
  "phrase",
  "prefix",
  "infix",
  "infix_terms",
  "fuzzy",
  "match_all",
]);
const TEXT_ENCODER = new TextEncoder();

function parseStrictSortBy(raw: unknown): SimpleSearchOptions["sort_by"] {
  if (raw === undefined || raw === null || raw === "") {
    return undefined;
  }
  if (typeof raw !== "string") {
    throw new BadRequestError(
      "invalid_sort_by",
      "sort_by must be one of relevance, year_desc, year_asc, id_asc, id_desc",
    );
  }
  switch (raw) {
    case "relevance":
      return "relevance";
    case "year_desc":
    case "year:desc":
      return "year_desc";
    case "year_asc":
    case "year:asc":
      return "year_asc";
    case "id_asc":
    case "id:asc":
      return "id_asc";
    case "id_desc":
    case "id:desc":
      return "id_desc";
    default:
      throw new BadRequestError(
        "invalid_sort_by",
        "sort_by must be one of relevance, year_desc, year_asc, id_asc, id_desc",
      );
  }
}

function parseStrictWeightParam(name: string, raw: string | null): number | undefined {
  if (raw === null || raw === "") {
    return undefined;
  }
  const n = Number(raw);
  if (!Number.isFinite(n) || n < 0) {
    throw new BadRequestError(
      "invalid_field_weights",
      `invalid \`${name}\`: expected finite non-negative number`,
    );
  }
  return n;
}

function parseStrictBoolField(name: string, raw: unknown, fallback: boolean): boolean {
  if (raw === undefined) {
    return fallback;
  }
  if (typeof raw !== "boolean") {
    throw new BadRequestError("invalid_param", `invalid \`${name}\`: expected boolean`);
  }
  return raw;
}

function parseStrictFilterObject(raw: unknown, filterFields: ReadonlySet<string>): FilterSpec {
  if (raw === undefined || raw === null) {
    return {};
  }
  if (typeof raw !== "object" || Array.isArray(raw)) {
    throw new BadRequestError("invalid_filter", "`filter` must be a JSON object");
  }
  const obj = raw as Record<string, unknown>;
  for (const key of Object.keys(obj)) {
    if (!ALLOWED_FILTER_KEYS.has(key) && !filterFields.has(key)) {
      throw new BadRequestError(
        "invalid_filter",
        `unknown filter field \`${key}\` (allowed: tenant_id, tenant_ids, status, statuses, exclude_statuses, category, categories, exclude_categories, year_min, year_max)`,
      );
    }
  }
  // No prototype, so that a field called `__proto__` is one like the others.
  const out = Object.create(null) as FilterSpec & AnyDoc;
  for (const key of filterFields) {
    if (!ALLOWED_FILTER_KEYS.has(key) && Object.hasOwn(obj, key)) {
      // The backend knows whether this is the tenant. It refuses one that is undefined.
      out[key] = obj[key] ?? undefined;
    }
  }
  for (const key of ["tenant_id", "tenant_ids"]) {
    if (obj[key] === null) {
      throw new BadRequestError("invalid_filter", missingTenant(key));
    }
  }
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
    out[key] = val;
  }
  if (obj["tenant_ids"] !== undefined) {
    if (!Array.isArray(obj["tenant_ids"])) {
      throw new BadRequestError("invalid_filter", "filter.tenant_ids must be an array of integers");
    }
    out.tenant_ids = obj["tenant_ids"].map((v) => {
      if (typeof v !== "number" || !Number.isInteger(v) || v < 0 || v > 0xffff_ffff) {
        throw new BadRequestError("invalid_filter", "filter.tenant_ids must contain u32 integers");
      }
      return v;
    });
  }
  for (const key of ["statuses", "exclude_statuses", "categories", "exclude_categories"] as const) {
    const val = obj[key];
    if (val === undefined || val === null) {
      continue;
    }
    if (!Array.isArray(val) || !val.every((x) => typeof x === "string")) {
      throw new BadRequestError("invalid_filter", `filter.${key} must be an array of strings`);
    }
    out[key] = val;
  }
  return out;
}

function mergeFilter(base: FilterSpec, override: unknown): FilterSpec {
  if (!isPlainObject(override)) {
    throw new Error("authorize() must return a plain object as the filter");
  }
  const merged = new Map<string, unknown>(Object.entries(base));
  // Also the properties that a loop would skip: a filter that goes unnoticed widens the search.
  for (const key of Object.getOwnPropertyNames(override)) {
    const value = override[key];
    if (lacksValue(value)) {
      throw new Error(`authorize() returned no value for filter field \`${key}\``);
    }
    merged.set(key, value);
  }
  return Object.fromEntries(merged);
}

async function readBoundedText(req: Request, maxBodyBytes: number): Promise<string | null> {
  if (!req.body) {
    const text = await req.text();
    return TEXT_ENCODER.encode(text).byteLength > maxBodyBytes ? null : text;
  }
  const reader = req.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) {
        break;
      }
      if (value && value.byteLength > 0) {
        total += value.byteLength;
        if (total > maxBodyBytes) {
          await reader.cancel().catch(() => {});
          return null;
        }
        chunks.push(value);
      }
    }
  } finally {
    reader.releaseLock();
  }
  const merged = new Uint8Array(total);
  let off = 0;
  for (const c of chunks) {
    merged.set(c, off);
    off += c.byteLength;
  }
  return new TextDecoder().decode(merged);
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

function isFilterOverrideWrapper(value: AnyDoc): boolean {
  const keys = Object.keys(value);
  const wrapperKeys = keys.filter((k) => k === "filter" || k === "limit").length;
  if (wrapperKeys > 0 && wrapperKeys < keys.length) {
    throw new Error(
      "authorize() mixed filter fields with `filter` or `limit`; return { filter: {...}, limit }",
    );
  }
  return wrapperKeys > 0;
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
  checkHandlerOptions(options);
  const resolved = resolveBackend(backend);
  const maxLimit = Math.max(1, Math.floor(options.maxLimit ?? 100));
  const defaultLimit = clampLimit(options.defaultLimit ?? 20, 20, maxLimit);
  const maxBodyBytes = Math.max(1024, Math.floor(options.maxBodyBytes ?? 65_536));
  const corsOrigin = options.corsOrigin;
  const allowIncludeDocs = options.allowIncludeDocs === true;
  const filterFields = new Set(options.filterFields);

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
      let offset: number;
      let needExactTotal: boolean;
      let needFacets: boolean;
      let enableProximityBoost: boolean;
      let highlightBody: boolean;
      let includeDocs: boolean;
      let explain = false;
      let sortBy: SimpleSearchOptions["sort_by"];
      let fieldWeights: SimpleSearchOptions["field_weights"];
      let excludeTerms: string[] | undefined;
      let highlightPre: string | undefined;
      let highlightPost: string | undefined;
      let snippetChars: number | undefined;

      if (method === "GET") {
        const params = new URL(req.url, "http://localhost").searchParams;
        for (const key of params.keys()) {
          if (!ALLOWED_GET_PARAMS.has(key) && !filterFields.has(key)) {
            throw new BadRequestError("invalid_param", `unknown query parameter \`${key}\``);
          }
        }
        const rawQ = params.get("q") ?? params.get("query");
        if (rawQ === null) {
          throw new BadRequestError(
            "missing_query",
            "missing required query parameter `q` (example: ?q=family+leave&limit=20)",
          );
        }
        simpleQuery = rawQ.trim();
        limit = clampLimit(params.get("limit"), defaultLimit, maxLimit);
        offset = clampOffset(params.get("offset"));
        filter = filterFromParams(params, filterFields);
        sortBy = parseStrictSortBy(params.get("sort_by"));
        const rawPre = params.get("highlight_pre");
        if (rawPre !== null && rawPre !== "") {
          highlightPre = rawPre;
        }
        const rawPost = params.get("highlight_post");
        if (rawPost !== null && rawPost !== "") {
          highlightPost = rawPost;
        }
        snippetChars = parseStrictUintParam("snippet_chars", params.get("snippet_chars"));
        const wTitle = parseStrictWeightParam("w_title", params.get("w_title"));
        const wCode = parseStrictWeightParam("w_code", params.get("w_code"));
        const wBody = parseStrictWeightParam("w_body", params.get("w_body"));
        if (wTitle !== undefined || wCode !== undefined || wBody !== undefined) {
          fieldWeights = {
            ...(wTitle !== undefined ? { title: wTitle } : {}),
            ...(wCode !== undefined ? { code: wCode } : {}),
            ...(wBody !== undefined ? { body: wBody } : {}),
          };
        }
        needExactTotal = parseBoolParam(
          "need_exact_total",
          params.get("need_exact_total") ?? params.get("exact_total"),
          false,
        );
        needFacets = parseBoolParam(
          "need_facets",
          params.get("need_facets") ?? params.get("facets"),
          false,
        );
        enableProximityBoost = parseBoolParam(
          "enable_proximity_boost",
          params.get("enable_proximity_boost") ?? params.get("proximity"),
          true,
        );
        highlightBody = parseBoolParam(
          "highlight_body",
          params.get("highlight_body") ?? params.get("snippets"),
          false,
        );
        includeDocs = parseBoolParam("include_docs", params.get("include_docs"), false);
        explain = parseBoolParam("explain", params.get("explain"), false);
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
        const rawText = await readBoundedText(req, maxBodyBytes);
        if (rawText === null) {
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
        for (const key of Object.keys(body)) {
          if (!ALLOWED_POST_KEYS.has(key)) {
            throw new BadRequestError("unknown_field", `unknown field '${key}' in POST body`);
          }
        }
        limit = clampLimit(body["limit"], defaultLimit, maxLimit);
        offset = clampOffset(body["offset"]);
        filter = parseStrictFilterObject(body["filter"], filterFields);
        needExactTotal = parseStrictBoolField("need_exact_total", body["need_exact_total"], false);
        needFacets = parseStrictBoolField("need_facets", body["need_facets"], false);
        enableProximityBoost = parseStrictBoolField(
          "enable_proximity_boost",
          body["enable_proximity_boost"],
          true,
        );
        highlightBody = parseStrictBoolField("highlight_body", body["highlight_body"], false);
        includeDocs = parseStrictBoolField("include_docs", body["include_docs"], false);
        explain = parseStrictBoolField("explain", body["explain"], false);
        sortBy = parseStrictSortBy(body["sort_by"]);
        if (body["field_weights"] !== undefined && body["field_weights"] !== null) {
          if (typeof body["field_weights"] !== "object" || Array.isArray(body["field_weights"])) {
            throw new BadRequestError("invalid_field_weights", "field_weights must be an object");
          }
          const fwObj = body["field_weights"] as Record<string, unknown>;
          const parsedFw: NonNullable<SimpleSearchOptions["field_weights"]> = {};
          for (const key of Object.keys(fwObj)) {
            if (key !== "title" && key !== "code" && key !== "body") {
              throw new BadRequestError(
                "invalid_field_weights",
                `unknown field_weights key ${JSON.stringify(key)}`,
              );
            }
            const v = fwObj[key];
            if (v !== undefined) {
              if (typeof v !== "number" || !Number.isFinite(v) || v < 0) {
                throw new BadRequestError(
                  "invalid_field_weights",
                  `field_weights.${key} must be a finite non-negative number`,
                );
              }
              parsedFw[key] = v;
            }
          }
          fieldWeights = parsedFw;
        }
        if (body["exclude_terms"] !== undefined && body["exclude_terms"] !== null) {
          if (
            !Array.isArray(body["exclude_terms"]) ||
            !body["exclude_terms"].every((x) => typeof x === "string")
          ) {
            throw new BadRequestError("invalid_param", "exclude_terms must be an array of strings");
          }
          excludeTerms = body["exclude_terms"];
        }
        if (body["highlight_pre"] !== undefined && body["highlight_pre"] !== null) {
          if (typeof body["highlight_pre"] !== "string") {
            throw new BadRequestError("invalid_param", "highlight_pre must be a string");
          }
          highlightPre = body["highlight_pre"];
        }
        if (body["highlight_post"] !== undefined && body["highlight_post"] !== null) {
          if (typeof body["highlight_post"] !== "string") {
            throw new BadRequestError("invalid_param", "highlight_post must be a string");
          }
          highlightPost = body["highlight_post"];
        }
        if (body["snippet_chars"] !== undefined && body["snippet_chars"] !== null) {
          const sc = body["snippet_chars"];
          if (typeof sc !== "number" || !Number.isInteger(sc) || sc < 0) {
            throw new BadRequestError(
              "invalid_param",
              "snippet_chars must be a non-negative integer",
            );
          }
          snippetChars = sc;
        }

        const textQ =
          typeof body["q"] === "string"
            ? body["q"]
            : typeof body["query"] === "string"
              ? body["query"]
              : undefined;
        if (textQ !== undefined) {
          simpleQuery = textQ.trim();
        } else if (
          body["query"] &&
          typeof body["query"] === "object" &&
          !Array.isArray(body["query"])
        ) {
          const rawQ = body["query"] as Record<string, unknown>;
          if (typeof rawQ["kind"] !== "string" || !ALLOWED_QUERY_KINDS.has(rawQ["kind"])) {
            throw new BadRequestError(
              "invalid_query",
              'structured `query.kind` must be one of "terms", "phrase", "prefix", "infix", "infix_terms", "fuzzy", or "match_all"',
            );
          }
          const queryCopy = { ...rawQ } as SearchRequest["query"];
          if (
            highlightBody &&
            (queryCopy.kind === "terms" ||
              queryCopy.kind === "phrase" ||
              queryCopy.kind === "prefix" ||
              queryCopy.kind === "infix" ||
              queryCopy.kind === "infix_terms")
          ) {
            queryCopy.highlight_body = true;
          }
          structuredReq = {
            query: queryCopy,
            filter,
            ...(excludeTerms ? { exclude_terms: excludeTerms } : {}),
            ...(fieldWeights ? { field_weights: fieldWeights } : {}),
            ...(sortBy ? { sort_by: sortBy } : {}),
            limit,
            offset,
            need_exact_total: needExactTotal,
            need_facets: needFacets,
            enable_proximity_boost: enableProximityBoost,
            include_docs: includeDocs,
            ...(highlightPre !== undefined ? { highlight_pre: highlightPre } : {}),
            ...(highlightPost !== undefined ? { highlight_post: highlightPost } : {}),
            ...(snippetChars !== undefined ? { snippet_chars: snippetChars } : {}),
            explain,
          };
        } else {
          throw new BadRequestError(
            "missing_query",
            'POST body must include either `"q": "<query>"` or `"query": { "kind": "terms"|"phrase"|"prefix"|"infix"|"infix_terms"|"fuzzy"|"match_all", ... }`',
          );
        }
      }

      if (includeDocs && !allowIncludeDocs) {
        return jsonResponse(
          403,
          {
            ok: false,
            code: "include_docs_disabled",
            error: "include_docs is disabled on this handler (opt in via allowIncludeDocs: true)",
          },
          corsOrigin,
        );
      }

      if (options.authorize) {
        const decision: unknown = await options.authorize(req, {
          query: simpleQuery,
          request: structuredReq,
          filter,
          limit,
        });
        if (decision instanceof Response) {
          if (corsOrigin && !decision.headers.has("access-control-allow-origin")) {
            const headers = new Headers(decision.headers);
            headers.set("access-control-allow-origin", corsOrigin);
            headers.set("access-control-allow-methods", "GET, POST, OPTIONS");
            headers.set("access-control-allow-headers", "content-type, authorization");
            return new Response(decision.body, {
              status: decision.status,
              statusText: decision.statusText,
              headers,
            });
          }
          return decision;
        }
        if (!isPlainObject(decision)) {
          throw new Error("authorize() must return a Response or a plain object");
        }
        if (isFilterOverrideWrapper(decision)) {
          if (Object.hasOwn(decision, "filter")) {
            filter = mergeFilter(filter, decision["filter"]);
          }
          if (decision["limit"] !== undefined) {
            limit = clampLimit(decision["limit"], defaultLimit, maxLimit);
          }
        } else {
          filter = mergeFilter(filter, decision);
        }
      }

      const result =
        structuredReq !== undefined
          ? await resolved.searchStructured({ ...structuredReq, filter, limit, offset })
          : await resolved.search(simpleQuery ?? "", {
              limit,
              offset,
              filter,
              ...(excludeTerms ? { exclude_terms: excludeTerms } : {}),
              ...(fieldWeights ? { field_weights: fieldWeights } : {}),
              ...(sortBy ? { sort_by: sortBy } : {}),
              need_exact_total: needExactTotal,
              need_facets: needFacets,
              enable_proximity_boost: enableProximityBoost,
              highlight_body: highlightBody,
              include_docs: includeDocs,
              ...(highlightPre !== undefined ? { highlight_pre: highlightPre } : {}),
              ...(highlightPost !== undefined ? { highlight_post: highlightPost } : {}),
              ...(snippetChars !== undefined ? { snippet_chars: snippetChars } : {}),
              explain,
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
      if (err instanceof TypeError || err instanceof RangeError) {
        return jsonResponse(
          400,
          { ok: false, code: "bad_request", error: err.message },
          corsOrigin,
        );
      }
      if (err instanceof Error && /invalid|unknown field|missing field/i.test(err.message)) {
        return jsonResponse(
          400,
          { ok: false, code: "invalid_query", error: err.message },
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
    const rawUrl = `http://${host}${req.url ?? "/"}`;
    let url: string;
    try {
      url = new URL(rawUrl).toString();
    } catch {
      res.statusCode = 400;
      makeHeaders(corsOrigin, { "content-type": "application/json; charset=utf-8" }).forEach(
        (value, key) => {
          res.setHeader(key, value);
        },
      );
      res.end(
        JSON.stringify({ ok: false, code: "invalid_url", error: "invalid Host or request URL" }),
      );
      return;
    }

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
