/** Maximum safe integer ID supported losslessly in JavaScript (`2^53 - 1`). */
export const MAX_SAFE_DOC_ID = Number.MAX_SAFE_INTEGER;

/** Document payload accepted by `upsert`, JSONL builds, and PostgreSQL CDC. */
export interface DocInput {
  /** Unsigned integer document ID (unique per index; JS clients enforce `0 <= id <= 2^53 - 1`). */
  id: number;
  /** Optional tenant partition ID for multi-tenant ACL filtering (`0` or `null` = unset). */
  tenant_id?: number | null;
  /** Optional categorical facet / filter string. */
  category?: string | null;
  /** Optional lifecycle status string (e.g. `"active"`, `"archived"`). */
  status?: string | null;
  /** Optional numeric year for range filtering (`year_min` / `year_max`; `0` or `null` = unset). */
  year?: number | null;
  /** Optional short identifier / SKU / slug indexed at `weight_code` (default `2.5x`). */
  code?: string | null;
  /** Document title indexed at `weight_title` (default `3.0x`). */
  title?: string | null;
  /** Full body text indexed at `weight_body` (default `1.0x`) and stored for snippets. */
  body?: string | null;
}

/** Document ID: an integer, or a string on indexes created with `id_type: "string"`. */
export type DocId = number | string;

/** Shape-agnostic document, for indexes that map their own field names. */
export type AnyDoc = Record<string, unknown>;

/**
 * Maps your field names onto the engine's fields. `title`, `code` and `body` can join several.
 * An engine field left out keeps reading its own name.
 */
export interface FieldMap {
  id?: string;
  title?: string | string[];
  code?: string | string[];
  body?: string | string[];
  /** Whole numbers from 0 to 4294967295. Map text identifiers to `category` or `status`. */
  tenant_id?: string;
  category?: string;
  status?: string;
  /** A year, or an ISO date whose year is indexed. */
  year?: string;
}

/** Outcome of a `sync`. */
export interface SyncReport {
  /** Documents added or changed. */
  written: number;
  /** Documents already stored with the same content. */
  unchanged: number;
  /** Documents removed because the sync did not include them. */
  deleted: number;
}

/** Outcome of an `update`. */
export interface UpdateReport {
  /** Documents changed. */
  count: number;
  /** IDs with no stored document. `update` never creates one. */
  missing: DocId[];
}

export interface SyncOptions {
  /** Limits which documents may be deleted, for example `{ tenant_id: 7 }`. */
  filter?: FilterSpec | AnyDoc;
  /** Allow a sync that received no documents to delete everything in scope. */
  allowEmpty?: boolean;
}

/** Supported Snowball stemmers (`"none"` disables stemming). */
export type StemmerMode =
  | "english"
  | "none"
  | "arabic"
  | "danish"
  | "dutch"
  | "finnish"
  | "french"
  | "german"
  | "greek"
  | "hungarian"
  | "italian"
  | "norwegian"
  | "portuguese"
  | "romanian"
  | "russian"
  | "spanish"
  | "swedish"
  | "tamil"
  | "turkish";

/** What the values of a field in `filters` are. */
export type FieldKind = "text" | "number" | "date" | "boolean";

/** Per-index schema persisted in `schema.json`. */
export interface IndexSchema {
  /** Snowball stemmer language (default `"english"`; `"none"` keeps exact surface tokens). */
  stemmer?: StemmerMode;
  /** BM25F title boost weight (default `3.0`). */
  weight_title?: number;
  /** BM25F code/identifier boost weight (default `2.5`). */
  weight_code?: number;
  /** BM25F body weight (default `1.0`). */
  weight_body?: number;
  /** Docs compressed per Zstd docstore block (`4`, `8`, or `16`; default `8`). */
  docstore_block_size?: 4 | 8 | 16;
  /** Bidirectional single-word synonym groups expanded at query time. */
  synonyms?: string[][];
  /** Your field names mapped onto the engine's fields. */
  fields?: FieldMap;
  /** Extra fields kept with each document and returned with it, but not searched or filtered. */
  stored?: string[];
  /**
   * Your fields to filter, count and sort by, such as `{ brand: "text", price: "number", created_at:
   * "date", in_stock: "boolean" }`. A list in a document gives it several values.
   */
  filters?: Record<string, FieldKind>;
  /**
   * One or two names from `filters`. Documents next to each other on disk then have similar values, which
   * makes filters and sorting by them faster.
   */
  disk_order?: string[];
  /**
   * Your fields that hold HTML. The index has the text a reader sees: no tags, and the sign for each
   * name such as `&amp;`.
   */
  html?: string[];
  /** `"string"` accepts UUIDs and other text IDs (default `"integer"`). */
  id_type?: "integer" | "string";
  /** What to do with a field that is neither mapped nor stored (default `"error"`). */
  unknown_fields?: "error" | "ignore" | "store";
}

/** Query-time per-field BM25F weights overriding index defaults. */
export interface FieldWeights {
  title?: number;
  code?: number;
  body?: number;
}

/** Sort order for search results. */
export type SortBy = "relevance" | "year_desc" | "year_asc" | "id_asc" | "id_desc";

/** Roaring-bitmap metadata filter pushed down before scoring. */
export interface FilterSpec {
  tenant_id?: number;
  tenant_ids?: number[];
  status?: string;
  statuses?: string[];
  exclude_statuses?: string[];
  category?: string;
  categories?: string[];
  exclude_categories?: string[];
  year_min?: number;
  year_max?: number;
}

/** A value of a field in `filters`. A date is text such as `"2026-03-01"`, or a `Date`. */
export type FieldValue = string | number | boolean | Date;

/** What a search can ask of a field in `filters`. All members of an object must hold. */
export type FieldFilter =
  | FieldValue
  /** One of these is enough. */
  | FieldValue[]
  | {
      /** All of these, in a field with several values. */
      all?: FieldValue[];
      /** None of these. Documents without a value pass. */
      not?: FieldValue | FieldValue[];
      /** The lowest value that passes. For numbers and dates. */
      min?: number | string | Date;
      /** The highest value that passes. A date without a time is all of that day. */
      max?: number | string | Date;
      /** Whether the document has a value. */
      exists?: boolean;
    };

/** What to count of a field in `filters`. A name alone counts its 10 most common values. */
export type Facet =
  | string
  /** The most common values: 10, or up to 1,000. */
  | { field: string; limit?: number }
  /** How many are below the first of these, between two of them, and from the last one on. */
  | { field: string; buckets: (number | string | Date)[] }
  /** One count for each period that has documents, for dates. */
  | {
      field: string;
      every: "hour" | "day" | "week" | "month" | "quarter" | "year";
      limit?: number;
    };

/** A value that a hit was sorted by. */
export type SortValue = string | number | boolean | null;

/** Field scope restriction for term, prefix, and infix queries. */
export type FieldMask = "all" | "title_and_code" | "title" | "code" | "body";

/** Tagged structured query discriminated by `kind`. */
export type QueryKind =
  | {
      kind: "terms";
      terms: string[];
      require_all?: boolean;
      field_mask?: FieldMask;
      highlight?: boolean;
    }
  | {
      kind: "phrase";
      terms: string[];
      slop?: number;
      /** The first word may be the end of a longer one, as in `"*foo bar"`. */
      open_start?: boolean;
      /** The last word may be the start of a longer one, as in `"foo bar*"`. */
      open_end?: boolean;
      field_mask?: FieldMask;
      highlight?: boolean;
    }
  | { kind: "prefix"; prefix: string; field_mask?: FieldMask; highlight?: boolean }
  | { kind: "infix"; needle: string; field_mask?: FieldMask; highlight?: boolean }
  | {
      kind: "infix_terms";
      needles: string[];
      require_all?: boolean;
      field_mask?: FieldMask;
      highlight?: boolean;
    }
  | {
      kind: "fuzzy";
      term: string;
      max_dist?: number;
      field_mask?: FieldMask;
      highlight?: boolean;
    }
  | { kind: "match_all" }
  | CombinedQuery;

/** Searches of any kind together: up to 32 parts, 8 deep. A phrase, a pattern or a list of words is one part. */
export interface CombinedQuery {
  kind: "combined";
  /** Each must match. */
  all?: QueryKind[];
  /** If there are any, one or more must match. */
  any?: QueryKind[];
  /** None may match. */
  none?: QueryKind[];
  /** These raise a document that matches, and change nothing else. */
  prefer?: QueryKind[];
  /** Marks all parts. Only on the outermost one, not on a part. */
  highlight?: boolean;
}

/** Structured search request accepted by `searchStructured` and `POST /indexes/:name/search`. */
export interface SearchRequest {
  query: QueryKind;
  filter?: FilterSpec | AnyDoc;
  exclude_terms?: string[];
  field_weights?: FieldWeights;
  sort_by?: SortBy;
  limit?: number;
  offset?: number;
  need_exact_total?: boolean;
  need_facets?: boolean;
  /**
   * Fields in `filters` whose values are counted. The answer has them in `counts`. A count ignores the
   * filter on its own field, so that a page can offer the other brands next to the chosen one.
   */
  facets?: Facet[];
  /**
   * The order of the hits, by fields in `filters`: `["price", "-created_at"]`, with `-` for the largest
   * first. Documents without a value come last. Equal ones come by relevance, or end with `"id"`.
   */
  sort?: string | string[];
  /** The `next` of a page, for the page after it. Needs a `sort` that ends with `"id"`. */
  after?: SortValue[];
  enable_proximity_boost?: boolean;
  include_docs?: boolean;
  highlight_pre?: string;
  highlight_post?: string;
  /** The most characters of text in a snippet, from 24 to 4,096: 180 when left out. */
  snippet_chars?: number;
  explain?: boolean;
  /** Adds `profile` to the response: where the search spent its time. */
  profile?: boolean;
  /** Takes words of six letters or more that no document has for near ones. See `corrected`. */
  correct_typos?: boolean;
  /** Leaves such words as they are, and says how to spell the search. See `did_you_mean`. Not together with
   * `correct_typos`. */
  suggest_spelling?: boolean;
  /**
   * Stop the search with an error after so many milliseconds: 2,000 when left out. `0` sets no limit. A server
   * has a limit of its own, and a search can ask it for less but not for more.
   */
  search_timeout_ms?: number;
}

/** Options for string-parsed queries (`search(q, opts)`). */
export interface SimpleSearchOptions {
  limit?: number;
  offset?: number;
  filter?: FilterSpec | AnyDoc;
  exclude_terms?: string[];
  field_weights?: FieldWeights;
  sort_by?: SortBy;
  need_exact_total?: boolean;
  need_facets?: boolean;
  /**
   * Fields in `filters` whose values are counted. The answer has them in `counts`. A count ignores the
   * filter on its own field, so that a page can offer the other brands next to the chosen one.
   */
  facets?: Facet[];
  /**
   * The order of the hits, by fields in `filters`: `["price", "-created_at"]`, with `-` for the largest
   * first. Documents without a value come last. Equal ones come by relevance, or end with `"id"`.
   */
  sort?: string | string[];
  /** The `next` of a page, for the page after it. Needs a `sort` that ends with `"id"`. */
  after?: SortValue[];
  enable_proximity_boost?: boolean;
  /** Adds `snippet` and `highlighted_title` to each hit. */
  highlight?: boolean;
  include_docs?: boolean;
  highlight_pre?: string;
  highlight_post?: string;
  /** The most characters of text in a snippet, from 24 to 4,096: 180 when left out. */
  snippet_chars?: number;
  explain?: boolean;
  /** Adds `profile` to the response: where the search spent its time. */
  profile?: boolean;
  /** Takes words of six letters or more that no document has for near ones. See `corrected`. */
  correct_typos?: boolean;
  /** Leaves such words as they are, and says how to spell the search. See `did_you_mean`. Not together with
   * `correct_typos`. */
  suggest_spelling?: boolean;
  /**
   * Stop the search with an error after so many milliseconds: 2,000 when left out. `0` sets no limit. A server
   * has a limit of its own, and a search can ask it for less but not for more.
   */
  search_timeout_ms?: number;
  /** Refuses a query with a sign that has no effect, such as `@titel mug`, an open quote or `mug AND`. The error
   * says where it is and what to write. For searches that a program writes, not for what people type. */
  strict_syntax?: boolean;
}

/** Options for `complete(q, opts)`. */
export interface CompleteOptions {
  /** How many completions to return: 5 when left out, 20 at most. */
  limit?: number;
  filter?: FilterSpec | AnyDoc;
  /** As for a search. */
  search_timeout_ms?: number;
}

/** Options for `searchIds(q, opts)`: all that decides which documents match, and `limit`. */
export interface IdsOptions {
  filter?: FilterSpec | AnyDoc;
  exclude_terms?: string[];
  /** A match only in fields of weight 0 does not count, as in a search. */
  field_weights?: FieldWeights;
  /** As for a search. See `corrected`. */
  correct_typos?: boolean;
  /** As for a search as text. */
  strict_syntax?: boolean;
  /** Return no more than this. With fewer IDs than `total_hits`, you do not have all of them. */
  limit?: number;
  /** As for a search. */
  search_timeout_ms?: number;
}

/** A structured search for `searchIds`, which has no snippets that could be marked. */
export type IdsQuery<Q = QueryKind> = Q extends QueryKind ? Omit<Q, "highlight"> : never;

/** The IDs of the documents that a search matches, not ranked. */
export interface MatchingIds<Id extends DocId = number> {
  /** Numbers in rising order. Text IDs come in no order that means anything. */
  ids: Id extends string ? string[] : Float64Array;
  /** How many documents match. As many as there are `ids`, unless you set a `limit`. */
  total_hits: number;
  /** With `correct_typos: true`: the words that no document has, and what each was taken for. */
  corrected?: Correction[];
}

/** Per-term breakdown returned when `explain: true`. */
export interface TermExplain {
  term: string;
  idf: number;
  tf_title: number;
  tf_code: number;
  tf_body: number;
  score: number;
}

/** Ranking explanation returned on each hit when `explain: true`. */
export interface ScoreExplain {
  total_score: number;
  base_score: number;
  proximity_or_phrase_boost: number;
  matched_fields: string[];
  terms: TermExplain[];
  /** For a combined search: what each part added. Together they are `total_score`. */
  parts?: PartExplain[];
}

/** One part of a combined search, as it is typed. */
export interface PartExplain {
  part: string;
  /** Whether the document has it. It adds nothing when the group around it does not match. */
  matched: boolean;
  score: number;
}

/** Single ranked search result hit. `D` is your document type and `Id` its ID type. */
export interface SearchHit<D = DocInput, Id extends DocId = number> {
  id: Id;
  score: number;
  /** The part of the body with the best matches, marked, when `highlight: true` is requested. */
  snippet?: string;
  /** The whole title, with its matches marked, when `highlight: true` is requested. */
  highlighted_title?: string;
  /** Populated when `include_docs: true` is requested. */
  doc?: D;
  /** Populated when `explain: true` is requested. */
  explanation?: ScoreExplain;
}

/** What a search counted of one field in `facets`. */
export interface FieldCounts {
  /** The most common first. Not for `buckets` or `every`. */
  values?: { value: string | number | boolean; count: number }[];
  /** `from` is the first value of each, and `to` the first one after it. */
  ranges?: { from?: string | number; to?: string | number; count: number }[];
  /** The lowest and highest value that the search found, of a number or date. */
  lowest?: string | number;
  highest?: string | number;
  /** Values that are not listed, and documents that have none of the listed ones. */
  left_out: { values: number; documents: number };
  /** Documents that have no value in the field. */
  without_value: number;
}

/** Per-facet hit counts returned when `need_facets: true`. */
export interface FacetCounts {
  tenants: [number, number][];
  statuses: [string, number][];
  categories: [string, number][];
  years: [number, number][];
}

/** Search response returned by all transports and `talonsearch/handler`. */
export interface SearchResponse<D = DocInput, Id extends DocId = number> {
  hits: SearchHit<D, Id>[];
  total_hits: number;
  facets?: FacetCounts;
  /** With `facets`: what was counted, by the names of the fields. */
  counts?: Record<string, FieldCounts>;
  /**
   * After a full page of a `sort` that ends with `"id"`: what `after` takes for the next one, which can be
   * empty. Without `next` no page follows.
   */
  next?: SortValue[];
  /** Populated when `profile: true` is requested. */
  profile?: SearchProfile;
  /** With `correct_typos: true`: the words that no document has, and what each was taken for. */
  corrected?: Correction[];
  /** With `suggest_spelling: true`: the whole search with its misspelled words replaced, to be searched for with
   * the same filter. */
  did_you_mean?: string;
  /** With `explain: true`, when the search found nothing: why. */
  no_hits?: NoHits;
}

/** What a search of several indexes finds. Each hit says which index it is from. */
export interface IndexesSearchResponse<
  D = DocInput,
  Id extends DocId = number,
> extends SearchResponse<D, Id> {
  hits: (SearchHit<D, Id> & { index: string })[];
}

/** Why a search found nothing. All counts are of documents that its filter allows. */
export interface NoHits {
  /** The likely reason, in a sentence. */
  reason: string;
  /** How many documents the filter allows. */
  documents: number;
  /** The first 16 words or patterns of the search, and how many documents have each. */
  words: { word: string; documents: number }[];
  /** How many documents the search finds without its excluded words, when it has any. */
  without_excluded?: number;
  /** Your names of the fields that were searched. */
  fields: string[];
  /** Fields that are only stored, so no search looks in them. */
  not_searched?: string[];
}

/** A word of the search, in lowercase, that was taken for another one. */
export interface Correction {
  word: string;
  taken_for: string;
}

/** Where one search spent its time. The four stages add up to `total_ms`. */
export interface SearchProfile {
  total_ms: number;
  /** Looking up and correcting words, and finding the words a prefix, substring or typo stands for. With one
   * segment and nothing in memory, the segment's own time includes this. */
  prepare_ms: number;
  segments_ms: number;
  /** Searching the documents that are still in memory. */
  memory_ms: number;
  /** Ordering the matches and fetching documents and snippets. */
  finish_ms: number;
  /** The segments were shared out between threads, so their times can add up to more. */
  parallel: boolean;
  memory_docs: number;
  segments: SegmentProfile[];
}

export interface SegmentProfile {
  docs: number;
  ms: number;
  /** Without `need_exact_total` a search may stop before it has counted them all. */
  matched: number;
  /** Blocks of up to 128 documents that were read from the words' lists. */
  doc_blocks: number;
  /** Blocks of word positions that were read. */
  position_blocks: number;
}

/** Immutable L1 segment summary statistics. */
export interface SegmentMeta {
  doc_count: number;
  avgdl_title: number;
  avgdl_code: number;
  avgdl_body: number;
  unique_stems: number;
  unique_surfaces: number;
  docstore_block_size?: number;
  /** Size of the documents before compression. */
  raw_bytes?: number;
}

/** Response from `GET /indexes/:name/stats`. */
export interface IndexStatsResponse {
  ok: boolean;
  name: string;
  schema: IndexSchema;
  /** All documents that a search can find, on disk and in memory. */
  documents: number;
  meta: SegmentMeta;
  l0_docs: number;
  segment_count: number;
}

/** Stats returned by `TalonNativeIndex.stats()`. */
export interface NativeStatsResponse {
  schema: IndexSchema;
  /** All documents that a search can find, on disk and in memory. */
  documents: number;
  meta: SegmentMeta;
  l0_docs: number;
  segment_count: number;
}

/** Single entry in a `POST /indexes/:name/msearch` or native `msearch` batch. */
export type MultiSearchItem = ({ q: string } & SimpleSearchOptions) | SearchRequest;
