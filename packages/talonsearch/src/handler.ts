import { captureAuthorizeFilter, noFilterValue } from "./batch.ts";
import {
  ALLOWED_GET_PARAMS,
  ALLOWED_POST_KEYS,
  BadRequestError,
  checkCompleteKeys,
  checkNames,
  checkQuery,
  clampLimit,
  clampOffset,
  facetField,
  disabledOption,
  filterFromParams,
  listParam,
  MAX_FILTER_BRANCHES,
  MAX_FILTER_DEPTH,
  parseBoolParam,
  parseDefaultOperator,
  parseFacets,
  parseGroupBy,
  parseSort,
  parseStrictBoolField,
  parseStrictFilterObject,
  parseStrictUintParam,
  readBoundedText,
  SWITCHES,
} from "./handler-input.ts";
import { TalonHttpError, type TalonHttpClient } from "./http.ts";
import { checkHandlerOptions, isPlainObject } from "./options.ts";
import type {
  AnyDoc,
  CompleteOptions,
  DocId,
  Filter,
  SearchRequest,
  SearchResponse,
  SimpleSearchOptions,
} from "./types.ts";

type AnySearchResponse = SearchResponse<object, DocId>;

/** Direct search backend satisfied natively by `TalonNativeIndex` (embedded or `openReadOnlyLive`). */
export interface TalonDirectBackend {
  search(query: string, opts?: SimpleSearchOptions): AnySearchResponse | Promise<AnySearchResponse>;
  searchStructured?(request: SearchRequest): AnySearchResponse | Promise<AnySearchResponse>;
  complete?(query: string, opts?: CompleteOptions): string[] | Promise<string[]>;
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
  filter: Filter;
  limit: number;
}

export type TalonAuthorizeResult =
  | Response
  | AnyDoc
  | { filter?: AnyDoc; limit?: number; include_private?: boolean };

export interface TalonHandlerOptions {
  /** Maximum `limit` accepted from callers (default `100`). */
  maxLimit?: number;
  /** Default `limit` when omitted by callers (default `20`). */
  defaultLimit?: number;
  /** Fields of the index that callers may filter by: none unless you name them. */
  filterFields?: string[];
  /**
   * Fields of the index whose values callers may count with `facets`: none unless you name
   * them. A count shows which values there are. A field that `authorize` filters by cannot be counted,
   * because a count ignores the filter on its own field.
   */
  facetFields?: string[];
  /** Fields of the index that callers may `sort` by: none unless you name them. */
  sortFields?: string[];
  /**
   * Fields of the index that callers may collapse with `group_by`: defaults to `facetFields`
   * (never `sortFields` or `filterFields`, because grouping exposes exact per-value counts).
   */
  groupFields?: string[];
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
   * Allow callers to set `highlight_pre`, `highlight_post` and `highlight_escape_html: false` (default
   * `false`). They decide what HTML a title or snippet has, so then your page must insert it as text.
   */
  allowHighlightMarkup?: boolean;
  /** Allow callers to ask how each hit got its score with `explain` (default `false`). */
  allowExplain?: boolean;
  /**
   * Server-side auth hook that keeps customers apart. Return a `Response` to reject (e.g. 401/403),
   * or return a filter / `{ filter, limit }` whose fields override any client-supplied values. Returning nothing, a field that is `undefined` or `null`, or one
   * that the index does not have, is an error, so a missing session value cannot turn into an
   * unfiltered search. For that, and when this throws, the caller gets a general 500, and
   * `console.error` the reason. Return `{}` to add no filter.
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
  readonly destroyed?: boolean;
  readonly writableEnded?: boolean;
  setHeader(name: string, value: string): unknown;
  end(chunk?: string | Uint8Array): unknown;
}

interface ResolvedBackend {
  search(query: string, opts: SimpleSearchOptions): Promise<AnySearchResponse>;
  searchStructured(request: SearchRequest): Promise<AnySearchResponse>;
  complete(query: string, opts: CompleteOptions): Promise<string[]>;
}

function resolveBackend(backend: TalonHandlerBackend): ResolvedBackend {
  // One that searches by itself, such as `client.index(name)`, can have a client or an index too.
  if (!("search" in backend)) {
    return {
      search: (q, opts) => backend.client.search(backend.index, q, opts),
      searchStructured: (req) => backend.client.searchStructured(backend.index, req),
      complete: (q, opts) => backend.client.complete(backend.index, q, opts),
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
    complete: async (q, opts) => {
      if (!backend.complete) {
        throw new BadRequestError(
          "unsupported_complete",
          "configured TalonSearch backend does not complete searches",
        );
      }
      return backend.complete(q, opts);
    },
  };
}

const SWITCH_LIST = Object.entries(SWITCHES) as [keyof typeof SWITCHES, boolean | undefined][];
const AS_SENT = [
  "exclude_terms",
  "weights",
  "after",
  "highlight_pre",
  "highlight_post",
  "snippet_chars",
] as const;

const WORTH_ANOTHER_TRY = new Set<unknown>(["search_timeout", "index_busy"]);
const INTERNAL_ERROR = {
  ok: false,
  code: "internal_error",
  error: "search backend request failed",
};

/**
 * `authorize` failed, or returned what cannot be used. The caller gets a general error and the log
 * the message, which has no filter values, and the `cause`.
 */
class AuthorizeError extends Error {}

const noValue = (key: string): string => `returned no value for filter field \`${key}\``;
const badValue = (key: string): string =>
  `returned a value for filter field \`${key}\` that cannot be used`;

function isBranchArray(value: unknown): value is AnyDoc[] {
  return Array.isArray(value) && value.length > 0 && value.every(isPlainObject);
}

/**
 * Validates an authorization policy's own combinator tree (depth, shared branch budget, and
 * non-empty branch objects) before merging, while preserving ordinary schema-field arrays.
 */
function validateAuthorizeCombinators(
  obj: AnyDoc,
  depth = 0,
  budget: { remaining: number } = { remaining: MAX_FILTER_BRANCHES },
): void {
  for (const key of Object.keys(obj)) {
    const value = obj[key];
    if ((key === "any" || key === "all") && Array.isArray(value)) {
      if (!value.some(isPlainObject)) {
        continue;
      }
      if (depth >= MAX_FILTER_DEPTH) {
        throw new AuthorizeError(
          `filter \`${key}\` nesting exceeds the limit of ${MAX_FILTER_DEPTH} levels`,
        );
      }
      if (value.length > budget.remaining) {
        throw new AuthorizeError(
          `filter has more than ${MAX_FILTER_BRANCHES} branches across \`any\`/\`all\``,
        );
      }
      budget.remaining -= value.length;
      for (const branch of value) {
        if (!isPlainObject(branch) || Object.keys(branch).length === 0) {
          throw new AuthorizeError(badValue(key));
        }
        validateAuthorizeCombinators(branch, depth + 1, budget);
      }
    }
  }
}

function combinatorStats(branches: AnyDoc[]): { depth: number; count: number } {
  let maxChild = 0;
  let count = branches.length;
  for (const branch of branches) {
    for (const key of ["any", "all"] as const) {
      const child = branch[key];
      if (isBranchArray(child)) {
        const sub = combinatorStats(child);
        if (sub.depth > maxChild) {
          maxChild = sub.depth;
        }
        count += sub.count;
      }
    }
  }
  return { depth: 1 + maxChild, count };
}

function collectFilterKeys(obj: AnyDoc, out: Set<string>): void {
  for (const key of Object.keys(obj)) {
    out.add(key);
    if ((key === "any" || key === "all") && isBranchArray(obj[key])) {
      for (const branch of obj[key]) {
        collectFilterKeys(branch, out);
      }
    }
  }
}

/** Collects every caller filter key that survives merging with `override`, including nested branches. */
function collectSurvivingCallerKeys(
  asked: Filter,
  overwrittenTop: ReadonlySet<string>,
): Set<string> {
  const surviving = new Set<string>();
  for (const key of Object.keys(asked)) {
    const val = (asked as AnyDoc)[key];
    if ((key === "any" || key === "all") && isBranchArray(val)) {
      if (!overwrittenTop.has(key)) {
        surviving.add(key);
        for (const branch of val) {
          collectFilterKeys(branch, surviving);
        }
      }
    } else if (!overwrittenTop.has(key)) {
      surviving.add(key);
    }
  }
  return surviving;
}

function mergeFilter(
  base: Filter,
  override: AnyDoc,
  filterFields: ReadonlySet<string>,
): { filter: Filter; overwrittenTop: Set<string> } {
  const merged = new Map<string, unknown>(Object.entries(base));
  const combinedAll: unknown[] = [];
  const overwrittenTop = new Set<string>();
  const isAllOrdinary = (): boolean =>
    filterFields.has("all") ||
    (merged.has("all") && !isBranchArray(merged.get("all"))) ||
    (Object.hasOwn(override, "all") && !isBranchArray(override["all"]));

  for (const key of Object.keys(override)) {
    const value = override[key];
    if (
      key === "any" &&
      merged.has("any") &&
      isBranchArray(merged.get("any")) &&
      isBranchArray(value)
    ) {
      if (isAllOrdinary()) {
        throw new AuthorizeError(
          "cannot combine `any` filters when `all` is an ordinary filter field",
        );
      }
      // Keep the deeper (or larger) `any` at root and nest only the other under `all` so depth and
      // branch budgets are preserved.
      const baseAny = merged.get("any") as AnyDoc[];
      const bs = combinatorStats(baseAny);
      const os = combinatorStats(value);
      const keepBase = bs.depth > os.depth || (bs.depth === os.depth && bs.count >= os.count);
      if (keepBase) {
        merged.set("any", baseAny);
        combinedAll.push({ any: value });
      } else {
        merged.set("any", value);
        combinedAll.push({ any: baseAny });
      }
    } else if (
      key === "all" &&
      merged.has("all") &&
      isBranchArray(merged.get("all")) &&
      isBranchArray(value)
    ) {
      combinedAll.push(...(merged.get("all") as unknown[]), ...value);
      merged.delete("all");
    } else {
      // Ordinary field override (including fields named `all`/`any` or empty arrays) always wins.
      merged.set(key, value);
      overwrittenTop.add(key);
    }
  }
  if (combinedAll.length > 0) {
    const existingAll = merged.get("all");
    merged.set("all", isBranchArray(existingAll) ? [...existingAll, ...combinedAll] : combinedAll);
  }
  return { filter: Object.fromEntries(merged) as Filter, overwrittenTop };
}

function isFilterOverrideWrapper(value: AnyDoc): boolean {
  const keys = Object.getOwnPropertyNames(value);
  const wrapperKeys = keys.filter(
    (k) => k === "filter" || k === "limit" || k === "include_private",
  ).length;
  if (wrapperKeys > 0 && wrapperKeys < keys.length) {
    throw new AuthorizeError(
      "mixed filter fields with `filter`, `limit`, or `include_private`; return { filter: {...}, limit, include_private }",
    );
  }
  return wrapperKeys > 0;
}

/** What `authorize` allows: the search with its filter, or its own answer. `decided` are the fields it set. */
async function decide(
  options: TalonHandlerOptions,
  req: Request,
  input: TalonAuthorizeInput,
  defaultLimit: number,
  maxLimit: number,
  filterFields: ReadonlySet<string>,
): Promise<
  | Response
  | {
      filter: Filter;
      limit: number;
      includePrivate: boolean;
      decided: string[];
      authOnlyKeys: string[];
      sharedAuthKeys: string[];
      override: Filter;
    }
> {
  const { filter: asked, limit: askedLimit } = input;
  try {
    const decision: unknown = await options.authorize?.(req, input);
    if (decision instanceof Response) {
      return decision;
    }
    if (!isPlainObject(decision)) {
      throw new AuthorizeError("must return a Response or a plain object");
    }
    const wrapped = isFilterOverrideWrapper(decision);
    const rawOverride = !wrapped
      ? decision
      : Object.hasOwn(decision, "filter")
        ? decision["filter"]
        : {};
    if (!isPlainObject(rawOverride)) {
      throw new AuthorizeError("must return a plain object as the filter");
    }
    // Capture once so getters and hidden properties cannot drift between validation and dispatch.
    const override = captureAuthorizeFilter(
      rawOverride,
      (key) => new AuthorizeError(noValue(key)),
      (key) => new AuthorizeError(badValue(key)),
    );
    validateAuthorizeCombinators(override);
    const { filter, overwrittenTop } = mergeFilter(asked, override, filterFields);
    const decidedSet = new Set<string>();
    collectFilterKeys(override, decidedSet);
    const survivingCallerKeys = collectSurvivingCallerKeys(asked, overwrittenTop);
    const decided = [...decidedSet];
    const authOnlyKeys: string[] = [];
    const sharedAuthKeys: string[] = [];
    const callerHasCombinator = survivingCallerKeys.has("any") || survivingCallerKeys.has("all");
    for (const key of decided) {
      if (
        !survivingCallerKeys.has(key) &&
        !(callerHasCombinator && (key === "any" || key === "all"))
      ) {
        authOnlyKeys.push(key);
      } else {
        sharedAuthKeys.push(key);
      }
    }
    let limit = askedLimit;
    if (wrapped && decision["limit"] !== undefined) {
      try {
        limit = clampLimit(decision["limit"], defaultLimit, maxLimit);
      } catch {
        throw new AuthorizeError("returned a `limit` that is no integer >= 1");
      }
    }
    let includePrivate = false;
    if (wrapped && decision["include_private"] !== undefined) {
      if (typeof decision["include_private"] !== "boolean") {
        throw new AuthorizeError("returned `include_private` that is not a boolean");
      }
      includePrivate = decision["include_private"];
    }
    return {
      filter,
      limit,
      includePrivate,
      decided,
      authOnlyKeys,
      sharedAuthKeys,
      override: override as Filter,
    };
  } catch (err) {
    throw err instanceof AuthorizeError ? err : new AuthorizeError("failed", { cause: err });
  }
}

/**
 * What is wrong with a filter field that `authorize` set, if that is why the backend refused the
 * search. Only the backend knows the fields of the index. Its text can repeat a value, so it is
 * neither passed on nor logged.
 */
function refusedField(err: unknown, decided: string[]): string | undefined {
  if (!(err instanceof Error)) {
    return undefined;
  }
  const text = err instanceof TalonHttpError ? err.detail : err.message;
  // Only the start: further on, it can repeat what the caller sent.
  const said = text.replace(/^invalid (?:search|completion) JSON: /, "");
  for (const key of decided) {
    if (said.startsWith(noFilterValue(key))) {
      return noValue(key);
    }
    const name = `\`${key}\``;
    if (
      said.startsWith(`unknown filter field ${name}`) ||
      said.startsWith(`cannot filter by ${name}`)
    ) {
      return `returned the filter field ${name}, on which this index cannot filter`;
    }
    if (
      said.startsWith(`filter ${name} `) ||
      said.startsWith(`each item in filter ${name} `) ||
      said.startsWith(`${name} must be `) ||
      ((key === "any" || key === "all") && said.startsWith("filter has more than "))
    ) {
      return badValue(key);
    }
  }
  return undefined;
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
  const filterFields = new Set(options.filterFields);
  const facetFields = new Set(options.facetFields);
  const sortFields = new Set(options.sortFields);
  const groupFields = new Set(options.groupFields ?? options.facetFields);
  const getParams = new Set([...ALLOWED_GET_PARAMS, ...filterFields]);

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

    let decided: string[] = [];
    let authOnlyKeys: string[] = [];
    let sharedAuthKeys: string[] = [];
    let authOverride: Filter | undefined;
    try {
      let simpleQuery: string | undefined;
      let structuredReq: SearchRequest | undefined;
      let filter: Filter;
      let limit: number;
      let includeDocs: boolean;
      let complete: boolean;
      const shared: SimpleSearchOptions = {};

      if (method === "GET") {
        const params = new URL(req.url, "http://localhost").searchParams;
        checkNames(
          params.keys(),
          getParams,
          "invalid_param",
          (key) => `unknown query parameter \`${key}\``,
        );
        const rawQ = params.get("q");
        if (rawQ === null) {
          throw new BadRequestError(
            "missing_query",
            "missing required query parameter `q` (example: ?q=family+leave&limit=20)",
          );
        }
        filter = filterFromParams(params, filterFields);
        complete = parseBoolParam("complete", params.get("complete"), false);
        if (complete) {
          checkCompleteKeys(params.keys(), filterFields);
        }
        limit = clampLimit(params.get("limit"), complete ? 5 : defaultLimit, maxLimit);
        shared.offset = clampOffset(params.get("offset"));
        // On an index with a field of that name, these are filters.
        if (!filterFields.has("sort")) {
          shared.sort = parseSort(listParam(params.get("sort")), sortFields);
        }
        if (!filterFields.has("facets")) {
          shared.facets = parseFacets(listParam(params.get("facets")), facetFields);
        }
        const rawGroupBy = filterFields.has("group_by") ? null : params.get("group_by");
        const rawGroupLimit = filterFields.has("group_limit") ? null : params.get("group_limit");
        shared.group_by = parseGroupBy(
          rawGroupBy === null || rawGroupBy === "" ? undefined : rawGroupBy,
          rawGroupLimit === "" ? null : rawGroupLimit,
          groupFields,
        );
        if (!filterFields.has("default_operator")) {
          shared.default_operator = parseDefaultOperator(params.get("default_operator"));
        }
        shared.highlight_pre = params.get("highlight_pre") || undefined;
        shared.highlight_post = params.get("highlight_post") || undefined;
        shared.snippet_chars = parseStrictUintParam("snippet_chars", params.get("snippet_chars"));
        for (const [name, off] of SWITCH_LIST) {
          shared[name] = parseBoolParam(name, params.get(name), off);
        }
        if (shared.highlight_escape_html === undefined) {
          delete shared.highlight_escape_html;
        }
        // After a space there is nothing to complete, and a trailing space ends a prefix_last_term word.
        simpleQuery = complete || shared.prefix_last_term ? rawQ : rawQ.trim();
        includeDocs = parseBoolParam("include_docs", params.get("include_docs"), false);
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
        checkNames(
          Object.keys(body),
          ALLOWED_POST_KEYS,
          "unknown_field",
          (key) => `unknown field \`${key}\` in POST body`,
        );
        complete = parseStrictBoolField("complete", body["complete"], false);
        if (complete) {
          checkCompleteKeys(Object.keys(body), filterFields);
        }
        limit = clampLimit(body["limit"], complete ? 5 : defaultLimit, maxLimit);
        shared.offset = clampOffset(body["offset"]);
        filter = parseStrictFilterObject(body["filter"], filterFields);
        shared.sort = parseSort(body["sort"], sortFields);
        shared.facets = parseFacets(body["facets"], facetFields);
        shared.group_by = parseGroupBy(body["group_by"], null, groupFields);
        shared.default_operator = parseDefaultOperator(body["default_operator"]);
        for (const [name, off] of SWITCH_LIST) {
          shared[name] = parseStrictBoolField(name, body[name], off);
        }
        if (shared.highlight_escape_html === undefined) {
          delete shared.highlight_escape_html;
        }
        includeDocs = parseStrictBoolField("include_docs", body["include_docs"], false);
        // The index says what is wrong with one of these.
        for (const name of AS_SENT) {
          (shared as AnyDoc)[name] = body[name] ?? undefined;
        }

        if ((body["q"] ?? null) !== null && (body["query"] ?? null) !== null) {
          throw new BadRequestError("invalid_query", "a search takes `q` or `query`, not both");
        }
        const textQ =
          typeof body["q"] === "string"
            ? body["q"]
            : typeof body["query"] === "string"
              ? body["query"]
              : undefined;
        if (textQ !== undefined) {
          simpleQuery = complete || shared.prefix_last_term ? textQ : textQ.trim();
        } else if (
          !complete &&
          body["query"] &&
          typeof body["query"] === "object" &&
          !Array.isArray(body["query"])
        ) {
          if (shared.default_operator !== undefined) {
            throw new BadRequestError(
              "invalid_query",
              "`default_operator` is for a search as text, in `q`; a structured one sets `require_all` itself",
            );
          }
          if (shared.prefix_last_term) {
            throw new BadRequestError(
              "invalid_query",
              "`prefix_last_term` is for a search as text, in `q`; a structured one writes `prefix` itself",
            );
          }
          const rawQ: unknown = body["query"];
          checkQuery(rawQ);
          const {
            default_operator: _unusedOp,
            prefix_last_term: _unusedPrefix,
            ...structuredShared
          } = shared;
          structuredReq = { query: rawQ, ...structuredShared, filter, limit };
        } else {
          throw new BadRequestError(
            "missing_query",
            'POST body must include either `"q": "<query>"` or `"query": { "kind": "terms"|"phrase"|"prefix"|"infix"|"infix_terms"|"fuzzy"|"combined"|"match_all", ... }`',
          );
        }
      }

      const disabled = disabledOption(shared, includeDocs, options);
      if (disabled) {
        return jsonResponse(403, { ok: false, ...disabled }, corsOrigin);
      }

      let includePrivate = false;
      if (options.authorize) {
        const input = { query: simpleQuery, request: structuredReq, filter, limit };
        const decision = await decide(options, req, input, defaultLimit, maxLimit, filterFields);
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
        ({
          filter,
          limit,
          includePrivate,
          decided,
          authOnlyKeys,
          sharedAuthKeys,
          override: authOverride,
        } = decision);
      }
      // Its count would show what the filter of `authorize` hides.
      const hidden = shared.facets
        ?.map(facetField)
        .find((name) => decided.includes(name as string));
      if (hidden !== undefined) {
        throw new BadRequestError(
          "invalid_param",
          `this route does not count \`${hidden as string}\``,
        );
      }
      const groupField =
        typeof shared.group_by === "string" ? shared.group_by : shared.group_by?.field;
      if (groupField !== undefined && decided.includes(groupField)) {
        throw new BadRequestError(
          "invalid_param",
          `this route does not group by \`${groupField}\``,
        );
      }

      if (complete) {
        const completions = await resolved.complete(simpleQuery ?? "", {
          limit,
          filter,
          ...(includePrivate ? { include_private: true } : {}),
        });
        return jsonResponse(200, { completions }, corsOrigin);
      }
      const opts = {
        ...shared,
        include_docs: includeDocs,
        ...(includePrivate ? { include_private: true } : {}),
        filter,
        limit,
      };
      const result =
        structuredReq !== undefined
          ? await resolved.searchStructured({ ...structuredReq, ...opts })
          : await resolved.search(simpleQuery ?? "", opts);
      return jsonResponse(200, result, corsOrigin);
    } catch (err) {
      let unusable = err instanceof AuthorizeError ? err.message : refusedField(err, authOnlyKeys);
      if (
        unusable === undefined &&
        authOverride !== undefined &&
        sharedAuthKeys.length > 0 &&
        refusedField(err, sharedAuthKeys) !== undefined
      ) {
        // Both caller and a nested `authorize()` branch referenced this field; validate the
        // authorization filter alone to tell a bad caller value (400) from a bad policy (500).
        try {
          await resolved.search("", { filter: authOverride, limit: 1 });
        } catch (probeErr) {
          unusable = refusedField(probeErr, decided);
        }
      }
      if (unusable !== undefined) {
        const why = err instanceof AuthorizeError && "cause" in err ? [err.cause] : [];
        console.error(`talonsearch/handler: authorize() ${unusable}`, ...why);
        return jsonResponse(500, INTERNAL_ERROR, corsOrigin);
      }
      if (err instanceof BadRequestError) {
        return jsonResponse(400, { ok: false, code: err.code, error: err.message }, corsOrigin);
      }
      // Of an index here or of a server. The caller can ask for less, or again, and gets an answer then.
      if (err instanceof Error && "code" in err && WORTH_ANOTHER_TRY.has(err.code)) {
        const error = err instanceof TalonHttpError ? err.detail : err.message;
        return jsonResponse(503, { ok: false, code: err.code, error }, corsOrigin);
      }
      if (err instanceof TalonHttpError && err.status >= 400 && err.status < 500) {
        return jsonResponse(
          err.status,
          { ok: false, code: err.code ?? "bad_request", error: err.detail },
          corsOrigin,
        );
      }
      // An index in this process throws these for a wrong search. A server answers with a status, so
      // here an error of its client, such as the `TypeError` of `fetch`, means that it did not answer.
      if (!("client" in backend) && err instanceof Error) {
        const isWrongValue = err instanceof TypeError || err instanceof RangeError;
        const isRefused = "code" in err && String(err.code).startsWith("invalid_");
        if (isWrongValue || isRefused || /invalid|unknown field|missing field/i.test(err.message)) {
          const code = isWrongValue ? "bad_request" : "invalid_query";
          return jsonResponse(400, { ok: false, code, error: err.message }, corsOrigin);
        }
      }
      console.error("talonsearch/handler: the search failed", err);
      return jsonResponse(500, INTERNAL_ERROR, corsOrigin);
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
    const isDisconnectedWriteError = (err: unknown): boolean => {
      if (res.destroyed || res.writableEnded) {
        return true;
      }
      const code =
        err && typeof err === "object" && "code" in err
          ? (err as { code?: unknown }).code
          : undefined;
      return (
        code === "EPIPE" ||
        code === "ECONNRESET" ||
        code === "ERR_STREAM_DESTROYED" ||
        code === "ERR_STREAM_WRITE_AFTER_END"
      );
    };
    const isBodyless = (status: number): boolean =>
      method === "HEAD" || status < 200 || status === 204 || status === 304;
    const sendJson = (status: number, payload: unknown, extra?: Record<string, string>): void => {
      try {
        res.statusCode = status;
        makeHeaders(corsOrigin, {
          "content-type": "application/json; charset=utf-8",
          ...extra,
        }).forEach((value, key) => {
          res.setHeader(key, value);
        });
        if (isBodyless(status)) {
          res.end();
        } else {
          res.end(JSON.stringify(payload));
        }
      } catch (err) {
        if (!isDisconnectedWriteError(err)) {
          throw err;
        }
      }
    };

    if (method !== "GET" && method !== "POST" && method !== "OPTIONS") {
      sendJson(
        405,
        {
          ok: false,
          code: "method_not_allowed",
          error: `method ${method} not allowed; use GET ?q=... or POST JSON`,
        },
        { allow: "GET, POST, OPTIONS" },
      );
      return;
    }

    const host =
      (Array.isArray(req.headers["host"]) ? req.headers["host"][0] : req.headers["host"]) ??
      "localhost";
    const rawUrl = `http://${host}${req.url ?? "/"}`;
    let url: string;
    try {
      url = new URL(rawUrl).toString();
    } catch {
      sendJson(400, { ok: false, code: "invalid_url", error: "invalid Host or request URL" });
      return;
    }

    let webReq: Request;
    try {
      const headers = new Headers();
      for (const [k, v] of Object.entries(req.headers)) {
        if (typeof v === "string") {
          headers.set(k, v);
        } else if (Array.isArray(v)) {
          headers.set(k, v.join(", "));
        }
      }

      let body: Uint8Array<ArrayBuffer> | undefined;
      if (method === "POST") {
        const chunks: Uint8Array[] = [];
        let total = 0;
        const encoder = new TextEncoder();
        for await (const chunk of req) {
          const bytes = typeof chunk === "string" ? encoder.encode(chunk) : chunk;
          total += bytes.byteLength;
          if (total > maxBodyBytes) {
            sendJson(413, {
              ok: false,
              code: "payload_too_large",
              error: `request body exceeds maxBodyBytes (${maxBodyBytes})`,
            });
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

      webReq = new Request(url, { method, headers, body });
    } catch {
      sendJson(400, {
        ok: false,
        code: "bad_request",
        error: "invalid request headers or interrupted request body",
      });
      return;
    }

    const webRes = await webHandler(webReq);
    let outBytes: Uint8Array;
    try {
      outBytes = new Uint8Array(await webRes.arrayBuffer());
    } catch (err) {
      console.error("talonsearch/handler: failed reading response body", err);
      sendJson(500, INTERNAL_ERROR);
      return;
    }
    try {
      res.statusCode = webRes.status;
      webRes.headers.forEach((value, key) => {
        res.setHeader(key, value);
      });
      if (isBodyless(webRes.status) || outBytes.byteLength === 0) {
        res.end();
      } else {
        res.end(outBytes);
      }
    } catch (err) {
      if (!isDisconnectedWriteError(err)) {
        throw err;
      }
    }
  };
}
