import { lacksValue, missingTenant } from "./batch.ts";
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
  filterFromParams,
  listParam,
  parseAfter,
  parseBoolParam,
  parseFacets,
  parseSort,
  parseStrictBoolField,
  parseStrictFilterObject,
  parseStrictSortBy,
  parseStrictUintParam,
  parseStrictWeightParam,
  readBoundedText,
} from "./handler-input.ts";
import { TalonHttpError, type TalonHttpClient } from "./http.ts";
import { checkHandlerOptions, isPlainObject } from "./options.ts";
import type {
  AnyDoc,
  CompleteOptions,
  DocId,
  Facet,
  FilterSpec,
  SearchRequest,
  SearchResponse,
  SimpleSearchOptions,
  SortValue,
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
   * Your own field names that callers may filter on, for indexes created with `fields` or `filters`.
   * Callers can always use the engine's names (`tenant_id`, `status`, ...).
   */
  filterFields?: string[];
  /**
   * Fields in `filters` of the index whose values callers may count with `facets`: none unless you name
   * them. A count shows which values there are. A field that `authorize` filters by cannot be counted,
   * because a count ignores the filter on its own field.
   */
  facetFields?: string[];
  /** Fields in `filters` of the index that callers may `sort` by: none unless you name them. */
  sortFields?: string[];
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
   * own field names work here too. Returning nothing, a field that is `undefined` or `null`, or one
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

function mergeFilter(base: FilterSpec, override: AnyDoc): FilterSpec {
  const merged = new Map<string, unknown>(Object.entries(base));
  // Also the properties that a loop would skip: a filter that goes unnoticed widens the search.
  for (const key of Object.getOwnPropertyNames(override)) {
    const value = override[key];
    if (lacksValue(value)) {
      throw new AuthorizeError(noValue(key));
    }
    try {
      JSON.stringify(value);
    } catch {
      throw new AuthorizeError(badValue(key));
    }
    merged.set(key, value);
  }
  return Object.fromEntries(merged);
}

function isFilterOverrideWrapper(value: AnyDoc): boolean {
  const keys = Object.keys(value);
  const wrapperKeys = keys.filter((k) => k === "filter" || k === "limit").length;
  if (wrapperKeys > 0 && wrapperKeys < keys.length) {
    throw new AuthorizeError(
      "mixed filter fields with `filter` or `limit`; return { filter: {...}, limit }",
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
): Promise<Response | { filter: FilterSpec; limit: number; decided: string[] }> {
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
    const override = !wrapped
      ? decision
      : Object.hasOwn(decision, "filter")
        ? decision["filter"]
        : {};
    if (!isPlainObject(override)) {
      throw new AuthorizeError("must return a plain object as the filter");
    }
    const filter = mergeFilter(asked, override);
    const decided = Object.getOwnPropertyNames(override);
    let limit = askedLimit;
    if (wrapped && decision["limit"] !== undefined) {
      try {
        limit = clampLimit(decision["limit"], defaultLimit, maxLimit);
      } catch {
        throw new AuthorizeError("returned a `limit` that is no integer >= 1");
      }
    }
    return { filter, limit, decided };
  } catch (err) {
    throw err instanceof AuthorizeError ? err : new AuthorizeError("failed", { cause: err });
  }
}

const LIST_FILTERS = new Set([
  "tenant_ids",
  "statuses",
  "exclude_statuses",
  "categories",
  "exclude_categories",
]);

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
    if (said.startsWith(missingTenant(key))) {
      return noValue(key);
    }
    const name = `\`${key}\``;
    if (
      said.startsWith(`unknown filter field ${name}`) ||
      said.startsWith(`cannot filter on ${name}`)
    ) {
      return `returned the filter field ${name}, on which this index cannot filter`;
    }
    if (
      [`filter ${name} `, `${name} must be `, `filter.${key} must `].some((s) => said.startsWith(s))
    ) {
      return badValue(key);
    }
  }
  const lists = decided.filter((key) => LIST_FILTERS.has(key));
  return lists.length > 0 && said.startsWith("invalid filter: ")
    ? badValue(lists.join("`, `"))
    : undefined;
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
  const allowIncludeDocs = options.allowIncludeDocs === true;
  const filterFields = new Set(options.filterFields);
  const facetFields = new Set(options.facetFields);
  const sortFields = new Set(options.sortFields);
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
    try {
      let simpleQuery: string | undefined;
      let structuredReq: SearchRequest | undefined;
      let filter: FilterSpec;
      let limit: number;
      let offset: number;
      let needExactTotal: boolean;
      let needFacets: boolean;
      let enableProximityBoost: boolean;
      let highlight: boolean;
      let includeDocs: boolean;
      let explain = false;
      let correctTypos = false;
      let suggestSpelling = false;
      let complete = false;
      let sortBy: SimpleSearchOptions["sort_by"];
      let sort: string[] | undefined;
      let after: SortValue[] | undefined;
      let facets: Facet[] | undefined;
      let fieldWeights: SimpleSearchOptions["field_weights"];
      let excludeTerms: string[] | undefined;
      let highlightPre: string | undefined;
      let highlightPost: string | undefined;
      let snippetChars: number | undefined;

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
        complete = parseBoolParam("complete", params.get("complete"), false);
        if (complete) {
          checkCompleteKeys(params.keys(), filterFields);
        }
        // After a space there is nothing to complete.
        simpleQuery = complete ? rawQ : rawQ.trim();
        limit = clampLimit(params.get("limit"), complete ? 5 : defaultLimit, maxLimit);
        offset = clampOffset(params.get("offset"));
        filter = filterFromParams(params, filterFields);
        sortBy = parseStrictSortBy(params.get("sort_by"));
        // On an index with a field of that name, these are filters.
        if (!filterFields.has("sort")) {
          sort = parseSort(listParam(params.get("sort")), sortFields);
        }
        if (!filterFields.has("facets")) {
          facets = parseFacets(listParam(params.get("facets")), facetFields);
        }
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
        needExactTotal = parseBoolParam("need_exact_total", params.get("need_exact_total"), false);
        needFacets = parseBoolParam("need_facets", params.get("need_facets"), false);
        enableProximityBoost = parseBoolParam(
          "enable_proximity_boost",
          params.get("enable_proximity_boost"),
          true,
        );
        highlight = parseBoolParam("highlight", params.get("highlight"), false);
        includeDocs = parseBoolParam("include_docs", params.get("include_docs"), false);
        explain = parseBoolParam("explain", params.get("explain"), false);
        correctTypos = parseBoolParam("correct_typos", params.get("correct_typos"), false);
        suggestSpelling = parseBoolParam("suggest_spelling", params.get("suggest_spelling"), false);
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
        offset = clampOffset(body["offset"]);
        filter = parseStrictFilterObject(body["filter"], filterFields);
        needExactTotal = parseStrictBoolField("need_exact_total", body["need_exact_total"], false);
        needFacets = parseStrictBoolField("need_facets", body["need_facets"], false);
        enableProximityBoost = parseStrictBoolField(
          "enable_proximity_boost",
          body["enable_proximity_boost"],
          true,
        );
        highlight = parseStrictBoolField("highlight", body["highlight"], false);
        includeDocs = parseStrictBoolField("include_docs", body["include_docs"], false);
        explain = parseStrictBoolField("explain", body["explain"], false);
        correctTypos = parseStrictBoolField("correct_typos", body["correct_typos"], false);
        suggestSpelling = parseStrictBoolField("suggest_spelling", body["suggest_spelling"], false);
        sortBy = parseStrictSortBy(body["sort_by"]);
        sort = parseSort(body["sort"], sortFields);
        after = parseAfter(body["after"]);
        facets = parseFacets(body["facets"], facetFields);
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
          simpleQuery = complete ? textQ : textQ.trim();
        } else if (
          !complete &&
          body["query"] &&
          typeof body["query"] === "object" &&
          !Array.isArray(body["query"])
        ) {
          const rawQ: unknown = body["query"];
          checkQuery(rawQ);
          const queryCopy = { ...rawQ };
          if (highlight && queryCopy.kind !== "match_all") {
            queryCopy.highlight = true;
          }
          structuredReq = {
            query: queryCopy,
            filter,
            ...(excludeTerms ? { exclude_terms: excludeTerms } : {}),
            ...(fieldWeights ? { field_weights: fieldWeights } : {}),
            ...(sortBy ? { sort_by: sortBy } : {}),
            ...(sort ? { sort } : {}),
            ...(after ? { after } : {}),
            ...(facets ? { facets } : {}),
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
            correct_typos: correctTypos,
            suggest_spelling: suggestSpelling,
          };
        } else {
          throw new BadRequestError(
            "missing_query",
            'POST body must include either `"q": "<query>"` or `"query": { "kind": "terms"|"phrase"|"prefix"|"infix"|"infix_terms"|"fuzzy"|"combined"|"match_all", ... }`',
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
        const input = { query: simpleQuery, request: structuredReq, filter, limit };
        const decision = await decide(options, req, input, defaultLimit, maxLimit);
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
        ({ filter, limit, decided } = decision);
      }
      // Its count would show what the filter of `authorize` hides.
      const hidden = facets?.map(facetField).find((name) => decided.includes(name as string));
      if (hidden !== undefined) {
        throw new BadRequestError(
          "invalid_param",
          `this route does not count \`${hidden as string}\``,
        );
      }

      if (complete) {
        const completions = await resolved.complete(simpleQuery ?? "", { limit, filter });
        return jsonResponse(200, { completions }, corsOrigin);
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
              ...(sort ? { sort } : {}),
              ...(after ? { after } : {}),
              ...(facets ? { facets } : {}),
              need_exact_total: needExactTotal,
              need_facets: needFacets,
              enable_proximity_boost: enableProximityBoost,
              highlight,
              include_docs: includeDocs,
              ...(highlightPre !== undefined ? { highlight_pre: highlightPre } : {}),
              ...(highlightPost !== undefined ? { highlight_post: highlightPost } : {}),
              ...(snippetChars !== undefined ? { snippet_chars: snippetChars } : {}),
              explain,
              correct_typos: correctTypos,
              suggest_spelling: suggestSpelling,
            });
      return jsonResponse(200, result, corsOrigin);
    } catch (err) {
      const unusable = err instanceof AuthorizeError ? err.message : refusedField(err, decided);
      if (unusable !== undefined) {
        const why = err instanceof AuthorizeError && "cause" in err ? [err.cause] : [];
        console.error(`talonsearch/handler: authorize() ${unusable}`, ...why);
        return jsonResponse(500, INTERNAL_ERROR, corsOrigin);
      }
      if (err instanceof BadRequestError) {
        return jsonResponse(400, { ok: false, code: err.code, error: err.message }, corsOrigin);
      }
      // Of an index here or of a server. The caller can ask for less and gets an answer then.
      if (err instanceof Error && "code" in err && err.code === "search_timeout") {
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
