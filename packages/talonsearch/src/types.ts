/** Document payload accepted by `upsert`, `upsertBatch`, JSONL builds, and PostgreSQL CDC. */
export interface DocInput {
  /** Unsigned integer document ID (unique per index). */
  id: number;
  /** Optional tenant partition ID for multi-tenant ACL filtering. */
  tenant_id?: number;
  /** Optional categorical facet / filter string. */
  category?: string;
  /** Optional lifecycle status string (e.g. `"active"`, `"archived"`). */
  status?: string;
  /** Optional numeric year for range filtering (`year_min` / `year_max`). */
  year?: number;
  /** Optional short identifier / SKU / slug indexed at `weight_code` (default `2.5x`). */
  code?: string;
  /** Document title indexed at `weight_title` (default `3.0x`). */
  title?: string;
  /** Full body text indexed at `weight_body` (default `1.0x`) and stored for snippets. */
  body?: string;
}

/** Per-index schema persisted in `schema.json`. */
export interface IndexSchema {
  /** `"english"` enables Snowball English stemming; `"none"` keeps exact surface tokens. */
  stemmer?: "english" | "none";
  /** Minimum substring length (`2` or `3`) for `*infix*` lookups, or `null` to disable. */
  min_infix_len?: number | null;
  /** BM25F title boost weight (default `3.0`). */
  weight_title?: number;
  /** BM25F code/identifier boost weight (default `2.5`). */
  weight_code?: number;
  /** BM25F body weight (default `1.0`). */
  weight_body?: number;
  /** Bidirectional single-word synonym groups expanded at query time. */
  synonyms?: string[][];
}

/** Roaring-bitmap metadata filter pushed down before scoring. */
export interface FilterSpec {
  tenant_id?: number;
  status?: string;
  category?: string;
  year_min?: number;
  year_max?: number;
}

/** Field scope restriction for term and infix queries. */
export type FieldMask = "all" | "title_and_code";

/** Tagged structured query discriminated by `kind`. */
export type QueryKind =
  | {
      kind: "terms";
      terms: string[];
      require_all?: boolean;
      field_mask?: FieldMask;
      highlight_body?: boolean;
    }
  | { kind: "phrase"; terms: string[]; highlight_body?: boolean }
  | { kind: "infix"; needle: string; field_mask?: FieldMask }
  | { kind: "fuzzy"; term: string; max_dist?: number };

/** Structured search request accepted by `searchStructured` and `POST /indexes/:name/search`. */
export interface SearchRequest {
  query: QueryKind;
  filter?: FilterSpec;
  limit?: number;
  need_exact_total?: boolean;
  need_facets?: boolean;
  enable_proximity_boost?: boolean;
}

/** Options for string-parsed queries (`search(q, opts)`). */
export interface SimpleSearchOptions {
  limit?: number;
  filter?: FilterSpec;
  need_exact_total?: boolean;
  need_facets?: boolean;
  enable_proximity_boost?: boolean;
  highlight_body?: boolean;
}

/** Single ranked search result hit. */
export interface SearchHit {
  id: number;
  score: number;
  snippet?: string;
}

/** Per-facet hit counts returned when `need_facets: true`. */
export interface FacetCounts {
  tenants: [number, number][];
  statuses: [string, number][];
  categories: [string, number][];
  years: [number, number][];
}

/** Search response returned by all transports and `talonsearch/handler`. */
export interface SearchResponse {
  hits: SearchHit[];
  total_hits: number;
  facets?: FacetCounts;
}

/** Immutable L1 segment summary statistics. */
export interface SegmentMeta {
  doc_count: number;
  avgdl_title: number;
  avgdl_code: number;
  avgdl_body: number;
  unique_stems: number;
  unique_surfaces: number;
}

/** Response from `GET /indexes/:name/stats`. */
export interface IndexStatsResponse {
  ok: boolean;
  name: string;
  schema: IndexSchema;
  meta: SegmentMeta;
  l0_docs: number;
  segment_count?: number;
}

/** Stats returned by `TalonNativeIndex.stats()`. */
export interface NativeStatsResponse {
  schema: IndexSchema;
  meta: SegmentMeta;
  l0_docs: number;
  segment_count: number;
}

/** Single entry in a `POST /indexes/:name/msearch` batch. */
export type MultiSearchItem = ({ q: string } & SimpleSearchOptions) | SearchRequest;
