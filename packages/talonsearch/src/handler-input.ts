/** Reads and checks what a caller sends to a search route: query parameters and JSON bodies. */
import { lacksValue, noFilterValue } from "./batch.ts";
import { closest } from "./options.ts";
import type {
  AnyDoc,
  DefaultOperator,
  Facet,
  Filter,
  GroupBy,
  QueryKind,
  SimpleSearchOptions,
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

/**
 * Takes the filters out of a query string, so that a field with the name of an option is only a filter. Only
 * the names in `filterFields` are filters.
 */
export function filterFromParams(
  params: URLSearchParams,
  filterFields: ReadonlySet<string>,
): Filter {
  // No prototype, so that a field called `__proto__` is one like the others.
  const out = Object.create(null) as Filter;
  for (const name of filterFields) {
    if (name !== "q" && params.has(name)) {
      // Only the backend knows which field is the customer. It refuses that one when it is undefined.
      out[name] = filterParam(params, name) || undefined;
      params.delete(name);
    }
  }
  return out;
}

export function parseBoolParam<Default extends boolean | undefined>(
  name: string,
  raw: string | null,
  defaultValue: Default,
): boolean | Default {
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

/** Options that are true or false, and what they are when left out. */
export const SWITCHES = {
  need_exact_total: false,
  enable_proximity_boost: true,
  highlight: false,
  // On, which `setEscape` says where it matters.
  highlight_escape_html: undefined,
  explain: false,
  allow_typos: false,
  // As the index has it.
  typed_words_first: undefined,
  suggest_spelling: false,
  prefix_last_term: false,
} as const;
const EITHER_WAY = [
  ...[
    "q",
    "limit",
    "offset",
    "sort",
    "facets",
    "group_by",
    "include_docs",
    "complete",
    "default_operator",
  ],
  ...["highlight_pre", "highlight_post", "snippet_chars"],
  ...Object.keys(SWITCHES),
];
export const ALLOWED_GET_PARAMS = new Set([...EITHER_WAY, "group_limit"]);
export const ALLOWED_POST_KEYS = new Set([
  ...EITHER_WAY,
  ...["query", "filter", "exclude_terms", "weights", "after"],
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
    if (!COMPLETE_KEYS.has(key) && !filterFields.has(key)) {
      throw new BadRequestError("invalid_param", `\`complete\` does not take \`${key}\``);
    }
  }
}

const TEXT_ENCODER = new TextEncoder();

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
    // Both are in every hit anyway.
    if (name !== "id" && by !== "relevance" && !allowed.has(name)) {
      refuseField("sort by", name, "sortFields", allowed);
    }
    return by;
  });
}

const MAX_GROUP_LIMIT = 10;

function parseGroupLimit(raw: unknown): number {
  const n =
    typeof raw === "number"
      ? raw
      : typeof raw === "string" && /^\d+$/.test(raw)
        ? Number(raw)
        : Number.NaN;
  if (!Number.isInteger(n) || n < 1 || n > MAX_GROUP_LIMIT) {
    throw new BadRequestError(
      "invalid_param",
      `invalid \`group_by.limit\`: expected integer from 1 to ${MAX_GROUP_LIMIT}`,
    );
  }
  return n;
}

export function parseGroupBy(
  raw: unknown,
  rawLimit: string | null,
  allowed: ReadonlySet<string>,
): GroupBy | undefined {
  if (raw === undefined || raw === null) {
    if (rawLimit !== null && rawLimit !== "") {
      throw new BadRequestError("invalid_param", "`group_limit` requires `group_by`");
    }
    return undefined;
  }
  if (typeof raw === "string") {
    if (raw === "") {
      throw new BadRequestError("invalid_param", "`group_by` field name must not be empty");
    }
    if (!allowed.has(raw)) {
      refuseField("group by", raw, "groupFields` or `facetFields", allowed);
    }
    if (rawLimit !== null && rawLimit !== "") {
      return { field: raw, limit: parseGroupLimit(rawLimit) };
    }
    return raw;
  }
  if (typeof raw === "object" && !Array.isArray(raw)) {
    const obj = raw as Record<string, unknown>;
    for (const key of Object.keys(obj)) {
      if (key !== "field" && key !== "limit") {
        const near = closest(key, ["field", "limit"]);
        throw new BadRequestError(
          "invalid_param",
          `unknown field \`${key}\` in \`group_by\`${near ? `; did you mean \`${near}\`?` : ""}`,
        );
      }
    }
    const field = obj["field"];
    if (typeof field !== "string" || field === "") {
      throw new BadRequestError("invalid_param", "`group_by.field` must be a non-empty string");
    }
    if (!allowed.has(field)) {
      refuseField("group by", field, "groupFields` or `facetFields", allowed);
    }
    const limitVal = obj["limit"];
    if (limitVal === undefined || limitVal === null) {
      return { field };
    }
    if (typeof limitVal !== "number") {
      throw new BadRequestError(
        "invalid_param",
        `invalid \`group_by.limit\`: expected integer from 1 to ${MAX_GROUP_LIMIT}`,
      );
    }
    return { field, limit: parseGroupLimit(limitVal) };
  }
  throw new BadRequestError(
    "invalid_param",
    "`group_by` must be a field name or `{ field, limit }`",
  );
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

export function parseDefaultOperator(raw: unknown): DefaultOperator | undefined {
  if (raw === undefined || raw === null || raw === "") {
    return undefined;
  }
  if (raw === "or" || raw === "and") {
    return raw;
  }
  throw new BadRequestError(
    "invalid_param",
    `invalid \`default_operator\`: expected "or" or "and"`,
  );
}

export function parseStrictBoolField<Default extends boolean | undefined>(
  name: string,
  raw: unknown,
  fallback: Default,
): boolean | Default {
  if (raw === undefined) {
    return fallback;
  }
  if (typeof raw !== "boolean") {
    throw new BadRequestError("invalid_param", `invalid \`${name}\`: expected boolean`);
  }
  return raw;
}

export const MAX_FILTER_DEPTH = 4;
export const MAX_FILTER_BRANCHES = 64;

export function parseStrictFilterObject(
  raw: unknown,
  filterFields: ReadonlySet<string>,
  depth = 0,
  budget: { remaining: number } = { remaining: MAX_FILTER_BRANCHES },
): Filter {
  // No prototype, so that a field called `__proto__` is one like the others.
  const out = Object.create(null) as Filter;
  if (raw === undefined) {
    return out;
  }
  // Null can be what is left of a filter that went missing.
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    throw new BadRequestError("invalid_filter", "`filter` must be a JSON object");
  }
  for (const [name, wanted] of Object.entries(raw)) {
    const isCombinatorName = name === "any" || name === "all";
    // Ordinary field arrays hold scalars; any array containing object elements under `any`/`all`
    // is always validated as combinator branches even if `any`/`all` is listed in `filterFields`.
    const hasObjectElements =
      Array.isArray(wanted) &&
      wanted.some((item) => typeof item === "object" && item !== null && !Array.isArray(item));
    if (isCombinatorName && (!filterFields.has(name) || hasObjectElements)) {
      if (depth >= MAX_FILTER_DEPTH) {
        throw new BadRequestError(
          "invalid_filter",
          `filter \`${name}\` nesting exceeds the limit of ${MAX_FILTER_DEPTH} levels`,
        );
      }
      if (!Array.isArray(wanted) || wanted.length === 0) {
        throw new BadRequestError(
          "invalid_filter",
          `filter \`${name}\` must be a non-empty array of filter objects`,
        );
      }
      if (wanted.length > budget.remaining) {
        throw new BadRequestError(
          "invalid_filter",
          `filter has more than ${MAX_FILTER_BRANCHES} branches across \`any\`/\`all\``,
        );
      }
      budget.remaining -= wanted.length;
      out[name] = wanted.map((branch) => {
        if (typeof branch !== "object" || branch === null || Array.isArray(branch)) {
          throw new BadRequestError(
            "invalid_filter",
            `each item in filter \`${name}\` must be a JSON object`,
          );
        }
        const parsed = parseStrictFilterObject(branch, filterFields, depth + 1, budget);
        if (Object.keys(parsed).length === 0) {
          throw new BadRequestError(
            "invalid_filter",
            `each item in filter \`${name}\` must have at least one filter condition`,
          );
        }
        return parsed;
      }) as Filter[string];
      continue;
    }
    if (!filterFields.has(name)) {
      refuseField("filter by", name, "filterFields", filterFields);
    }
    // Nested missing/null values cannot be carried via top-level `unset_filters` and must fail as
    // 400 before touching direct or HTTP backends.
    if (depth > 0 && (wanted === null || wanted === undefined)) {
      throw new BadRequestError("invalid_filter", noFilterValue(name));
    }
    if (typeof wanted === "object" && wanted !== null && lacksValue(wanted)) {
      throw new BadRequestError("invalid_filter", noFilterValue(name));
    }
    // The backend refuses a customer that is undefined, and says so.
    out[name] = (wanted ?? undefined) as Filter[string];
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

/**
 * Says with marked text that it is escaped, because a server of an earlier version leaves it as it is.
 * Ordinary searches say nothing, which keeps the native binary fast path.
 */
export function setEscape(shared: SimpleSearchOptions): void {
  if (shared.highlight) {
    shared.highlight_escape_html ??= true;
  } else if (shared.highlight_escape_html === undefined) {
    delete shared.highlight_escape_html;
  }
}

/** An option that the caller sent and that the handler takes only when it is turned on. */
export function disabledOption(
  sent: SimpleSearchOptions,
  includeDocs: boolean,
  on: { allowIncludeDocs?: boolean; allowHighlightMarkup?: boolean; allowExplain?: boolean },
): { code: string; error: string } | undefined {
  const markup =
    sent.highlight_pre !== undefined
      ? "highlight_pre"
      : sent.highlight_post !== undefined
        ? "highlight_post"
        : sent.highlight_escape_html === false && "highlight_escape_html=false";
  const say = (what: string, code: string, option: string) => ({
    code,
    error: `${what} is disabled on this handler (opt in via ${option}: true)`,
  });
  if (includeDocs && on.allowIncludeDocs !== true) {
    return say("include_docs", "include_docs_disabled", "allowIncludeDocs");
  }
  if (markup && on.allowHighlightMarkup !== true) {
    return say(markup, "highlight_markup_disabled", "allowHighlightMarkup");
  }
  if (sent.explain && on.allowExplain !== true) {
    return say("explain", "explain_disabled", "allowExplain");
  }
  return undefined;
}
