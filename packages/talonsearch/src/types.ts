export interface DocInput {
  id: number;
  tenant_id?: number;
  category?: string;
  status?: string;
  year?: number;
  code?: string;
  title?: string;
  body?: string;
}

export interface IndexSchema {
  stemmer?: "english" | "none";
  min_infix_len?: number | null;
  weight_title?: number;
  weight_code?: number;
  weight_body?: number;
  synonyms?: string[][];
}

export interface FilterSpec {
  tenant_id?: number;
  status?: string;
  category?: string;
  year_min?: number;
  year_max?: number;
}

export type FieldMask = "all" | "title_and_code";

export type QueryKind =
  | { kind: "terms"; terms: string[]; require_all?: boolean; field_mask?: FieldMask }
  | { kind: "phrase"; terms: string[]; highlight_body?: boolean }
  | { kind: "infix"; needle: string; field_mask?: FieldMask }
  | { kind: "fuzzy"; term: string; max_dist?: number };

export interface SearchRequest {
  query: QueryKind;
  filter?: FilterSpec;
  limit?: number;
  need_exact_total?: boolean;
  need_facets?: boolean;
  enable_proximity_boost?: boolean;
}

export interface SimpleSearchOptions {
  limit?: number;
  filter?: FilterSpec;
  need_exact_total?: boolean;
  need_facets?: boolean;
  enable_proximity_boost?: boolean;
}

export interface SearchHit {
  id: number;
  score: number;
  snippet?: string;
}

export interface FacetCounts {
  tenants: [number, number][];
  statuses: [string, number][];
  categories: [string, number][];
  years: [number, number][];
}

export interface SearchResponse {
  hits: SearchHit[];
  total_hits: number;
  facets?: FacetCounts;
}

export interface SegmentMeta {
  doc_count: number;
  avgdl_title: number;
  avgdl_code: number;
  avgdl_body: number;
  unique_stems: number;
  unique_surfaces: number;
}
