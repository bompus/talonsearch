/** Reads and checks what a caller sends to a search route: query parameters and JSON bodies. */
import { missingTenant } from "./batch.ts";
import { closest } from "./options.ts";
import type {
  AnyDoc,
  Facet,
  FilterSpec,
  QueryKind,
  SimpleSearchOptions,
  SortValue,
} from "./types.ts";

export class BadRequestError extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.code = code;
  }
}

export function parseStrictUintParam(name: string, raw: string | null): number | undefined {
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

const GET_FILTERS = new Set(["tenant_id", "year_min", "year_max", "status", "category"]);

// Takes the filter out of `params`, so that a field of the index with the name of an option is only a filter.
export function filterFromParams(
  params: URLSearchParams,
  filterFields: ReadonlySet<string>,
): FilterSpec {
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
    if (key !== "q" && !GET_FILTERS.has(key) && params.has(key)) {
      // The backend knows whether this is the tenant. It refuses one that is undefined.
      out[key] = filterParam(params, key) || undefined;
      params.delete(key);
    }
  }
  return out;
}

export function parseBoolParam(name: string, raw: string | null, defaultValue: boolean): boolean {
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

export function clampLimit(raw: unknown, defaultLimit: number, maxLimit: number): number {
  if (raw === undefined || raw === null || raw === "") {
    return Math.min(defaultLimit, maxLimit);
  }
  const n = typeof raw === "number" ? raw : typeof raw === "string" ? Number(raw) : Number.NaN;
  if (!Number.isFinite(n) || !Number.isInteger(n) || n < 1) {
    throw new BadRequestError("invalid_limit", "invalid `limit`: expected integer >= 1");
  }
  return Math.min(n, maxLimit);
}

export function clampOffset(raw: unknown): number {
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
export const ALLOWED_GET_PARAMS = new Set([
  "q",
  "limit",
  "offset",
  "tenant_id",
  "status",
  "category",
  "year_min",
  "year_max",
  "sort_by",
  "sort",
  "need_exact_total",
  "need_facets",
  "facets",
  "enable_proximity_boost",
  "highlight",
  "highlight_pre",
  "highlight_post",
  "snippet_chars",
  "w_title",
  "w_code",
  "w_body",
  "include_docs",
  "explain",
  "correct_typos",
  "suggest_spelling",
  "complete",
]);
export const ALLOWED_POST_KEYS = new Set([
  "q",
  "query",
  "limit",
  "offset",
  "filter",
  "exclude_terms",
  "field_weights",
  "sort_by",
  "sort",
  "after",
  "need_exact_total",
  "need_facets",
  "facets",
  "enable_proximity_boost",
  "highlight",
  "include_docs",
  "highlight_pre",
  "highlight_post",
  "snippet_chars",
  "explain",
  "correct_typos",
  "suggest_spelling",
  "complete",
]);
/** What a caller can send with `complete`, beside filters. */
const COMPLETE_KEYS = new Set(["q", "query", "limit", "filter", "complete"]);
const QUERY_KINDS = new Set([
  "terms",
  "phrase",
  "prefix",
  "infix",
  "infix_terms",
  "fuzzy",
  "match_all",
  "combined",
]);
const MAX_QUERY_DEPTH = 8;

/** Refuses kinds of queries that there are not, anywhere in a combined one. The engine checks the rest. */
export function checkQuery(query: unknown): asserts query is QueryKind {
  let level = [query];
  for (let depth = 0; level.length > 0; depth++) {
    if (depth > MAX_QUERY_DEPTH) {
      throw new BadRequestError(
        "invalid_query",
        `groups in a query can be ${MAX_QUERY_DEPTH} deep at most`,
      );
    }
    const inner: unknown[] = [];
    for (const part of level) {
      const fields = (typeof part === "object" && part !== null ? part : {}) as AnyDoc;
      if (typeof fields["kind"] !== "string" || !QUERY_KINDS.has(fields["kind"])) {
        throw new BadRequestError(
          "invalid_query",
          'structured `query.kind` must be one of "terms", "phrase", "prefix", "infix", "infix_terms", "fuzzy", "combined", or "match_all"',
        );
      }
      if (fields["kind"] === "combined") {
        for (const list of ["all", "any", "none", "prefer"]) {
          const parts = fields[list] ?? [];
          if (!Array.isArray(parts)) {
            throw new BadRequestError("invalid_query", `\`${list}\` must be an array of queries`);
          }
          for (const p of parts) {
            inner.push(p);
          }
        }
      }
    }
    level = inner;
  }
}
/** Refuses the options of a search, which would do nothing. */
export function checkCompleteKeys(keys: Iterable<string>, filterFields: ReadonlySet<string>): void {
  for (const key of keys) {
    if (!COMPLETE_KEYS.has(key) && !ALLOWED_FILTER_KEYS.has(key) && !filterFields.has(key)) {
      throw new BadRequestError("invalid_param", `\`complete\` does not take \`${key}\``);
    }
  }
}

const SORT_ORDERS = ["relevance", "year_desc", "year_asc", "id_asc", "id_desc"] as const;
const TEXT_ENCODER = new TextEncoder();

export function parseStrictSortBy(raw: unknown): SimpleSearchOptions["sort_by"] {
  if (raw === undefined || raw === null || raw === "") {
    return undefined;
  }
  const order = SORT_ORDERS.find((o) => o === raw);
  if (order === undefined) {
    const near = typeof raw === "string" ? closest(raw, [...SORT_ORDERS]) : undefined;
    throw new BadRequestError(
      "invalid_sort_by",
      `sort_by must be one of ${SORT_ORDERS.join(", ")}${near ? `; did you mean \`${near}\`?` : ""}`,
    );
  }
  return order;
}

/** Names in a query string, such as `price,-created_at`. */
export function listParam(raw: string | null): string[] | undefined {
  const names = raw?.split(",").map((name) => name.trim());
  const given = names?.filter((name) => name !== "");
  return given?.length ? given : undefined;
}

/** What a visitor may do with a field is up to the application, so anything else is refused. */
function refuseField(what: string, name: string, option: string, allowed: Iterable<string>): never {
  const known = [...allowed];
  const near = closest(name, known);
  const hint = near
    ? `; did you mean \`${near}\`?`
    : known.length > 0
      ? `; it takes ${known.join(", ")}`
      : ` (allow fields with \`${option}\`)`;
  throw new BadRequestError("invalid_param", `this route does not ${what} \`${name}\`${hint}`);
}

export function parseFacets(raw: unknown, allowed: ReadonlySet<string>): Facet[] | undefined {
  if (raw === undefined || raw === null) {
    return undefined;
  }
  if (!Array.isArray(raw)) {
    throw new BadRequestError("invalid_param", "`facets` must be an array");
  }
  for (const facet of raw as unknown[]) {
    const name = facetField(facet);
    if (typeof name !== "string") {
      throw new BadRequestError(
        "invalid_param",
        "a facet must be the name of a field, or an object with `field`",
      );
    }
    if (!allowed.has(name)) {
      refuseField("count", name, "facetFields", allowed);
    }
  }
  // The index knows what else a facet takes.
  return raw as Facet[];
}

export function facetField(facet: unknown): unknown {
  return typeof facet === "object" && facet !== null && Object.hasOwn(facet, "field")
    ? (facet as { field: unknown }).field
    : facet;
}

export function parseSort(raw: unknown, allowed: ReadonlySet<string>): string[] | undefined {
  if (raw === undefined || raw === null || raw === "") {
    return undefined;
  }
  const list: unknown[] = Array.isArray(raw) ? raw : [raw];
  return list.map((by) => {
    if (typeof by !== "string") {
      throw new BadRequestError("invalid_param", "`sort` must be an array of names");
    }
    const name = by.replace(/^-/, "");
    // As in `sort_by`. Both are in every hit anyway.
    if (name !== "id" && by !== "relevance" && !allowed.has(name)) {
      refuseField("sort by", name, "sortFields", allowed);
    }
    return by;
  });
}

export function parseAfter(raw: unknown): SortValue[] | undefined {
  if (raw === undefined || raw === null) {
    return undefined;
  }
  const isValue = (v: unknown): boolean =>
    v === null || ["string", "number", "boolean"].includes(typeof v);
  if (!Array.isArray(raw) || !raw.every(isValue)) {
    throw new BadRequestError("invalid_param", "`after` must be the `sort` of a hit");
  }
  return raw as SortValue[];
}

/** Refuses names that are not in `known`, and says which one may be meant. */
export function checkNames(
  names: Iterable<string>,
  known: ReadonlySet<string>,
  code: string,
  wrong: (name: string) => string,
): void {
  for (const name of names) {
    if (!known.has(name)) {
      const near = closest(name, [...known]);
      throw new BadRequestError(code, wrong(name) + (near ? `; did you mean \`${near}\`?` : ""));
    }
  }
}

export function parseStrictWeightParam(name: string, raw: string | null): number | undefined {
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

export function parseStrictBoolField(name: string, raw: unknown, fallback: boolean): boolean {
  if (raw === undefined) {
    return fallback;
  }
  if (typeof raw !== "boolean") {
    throw new BadRequestError("invalid_param", `invalid \`${name}\`: expected boolean`);
  }
  return raw;
}

export function parseStrictFilterObject(
  raw: unknown,
  filterFields: ReadonlySet<string>,
): FilterSpec {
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

export async function readBoundedText(req: Request, maxBodyBytes: number): Promise<string | null> {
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
