/** Maximum safe integer ID supported losslessly in JavaScript (`2^53 - 1`). */
export const MAX_SAFE_DOC_ID = Number.MAX_SAFE_INTEGER;

/** A document of an index without settings. */
export interface DocInput {
  /** A whole number that no other document has (`0 <= id <= 2^53 - 1` from JavaScript). */
  id: number;
  title?: string | null;
  body?: string | null;
}

/** Document ID: a whole number, or a text when the index has a `text_id`. */
export type DocId = number | string;

/** A document with any fields. */
export type AnyDoc = Record<string, unknown>;

type Word =
  | "id"
  | "text_id"
  | "title"
  | "heading"
  | "code"
  | "text"
  | "html"
  | "private"
  | "customer"
  | "filter"
  | "number"
  | "date"
  | "keep";

/**
 * What a field is, in one word or several, such as `"text filter"`:
 * - `id`, `text_id`: what identifies a document, a whole number or a text;
 * - `title`, `heading`, `code`, `text`: searched, from what counts most to what counts least;
 * - `html`: the same, for text with tags;
 * - `customer`: keeps customers apart;
 * - `filter`, `number`, `date`: to filter, count and sort by;
 * - `keep`: only returned.
 */
export type FieldWords = Word | `${Word} ${string}`;

/** The longer form says how much a match in a field to search counts. */
export type Field = FieldWords | { is: FieldWords; weight?: number };

/** Every field of your documents, such as `{ name: "title", brand: "text filter", price: "number" }`. */
export type FieldList = Record<string, Field>;

type Split<S> = S extends `${infer First} ${infer Rest}` ? First | Split<Rest> : S;
type WordsOf<F> = Split<F extends { is: infer S } ? S : F>;
type NamesWith<L, W> = {
  [N in keyof L & string]: [Extract<WordsOf<L[N]>, W>] extends [never] ? never : N;
}[keyof L & string];
/** `Known` for a list that the compiler can read, and `Any` for one that is only known when it runs. */
type IfKnown<L, Known, Any> = string extends keyof L ? Any : Known;

type FilterWord = "filter" | "number" | "date";
type FilterName<L> = IfKnown<L, NamesWith<L, FilterWord>, string>;
type IdName<L> = [NamesWith<L, "id" | "text_id">] extends [never]
  ? "id"
  : NamesWith<L, "id" | "text_id">;

/** The ID of a document of an index with these fields. */
export type IdOf<L extends FieldList> = IfKnown<
  L,
  [NamesWith<L, "text_id">] extends [never] ? number : string,
  DocId
>;

type Several<T> = T | readonly T[];
type Stored<W> = "keep" extends W
  ? unknown
  : "customer" extends W
    ? number
    : "number" extends W
      ? Several<number>
      : "date" extends W
        ? Several<string | Date>
        : "filter" extends W
          ? Several<string | number | boolean>
          : Several<string>;

/** A document of an index with these fields. */
export type DocOf<L extends FieldList> = IfKnown<
  L,
  { [N in IdName<L>]: IdOf<L> } & {
    [N in Exclude<keyof L & string, IdName<L>>]?: Stored<WordsOf<L[N]>> | null;
  },
  AnyDoc
>;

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

/** `filter` limits which documents may be deleted, for example `{ shop: 7 }`. */
export type SyncOptions<L extends FieldList = FieldList> = Pick<FieldOptions<L>, "filter"> & {
  /** Allow a sync that received no documents to delete everything in scope. */
  allowEmpty?: boolean;
};

/** The languages whose word endings a search can ignore. `"none"` finds words only as they are written. */
export type Language =
  | "english"
  | "none"
  | "arabic"
  | "catalan"
  | "czech"
  | "danish"
  | "dutch"
  | "estonian"
  | "finnish"
  | "french"
  | "german"
  | "greek"
  | "hindi"
  | "hungarian"
  | "indonesian"
  | "italian"
  | "lithuanian"
  | "norwegian"
  | "persian"
  | "polish"
  | "portuguese"
  | "romanian"
  | "russian"
  | "serbian"
  | "spanish"
  | "swedish"
  | "tamil"
  | "turkish"
  | "ukrainian";

/** The settings of an index. */
export interface IndexSchema<L extends FieldList = FieldList> {
  /**
   * Every field of your documents, and what it is. Without it, documents have an `id`, a `title` and a
   * `body`. Similar documents lie next to each other on disk, by the first `filter` and then the first
   * `number` or `date`, which makes filters by these faster.
   */
  fields?: L;
  /** Whose word endings a search ignores (default `"english"`). */
  language?: Language;
  /** Groups of words that a search takes for each other. */
  synonyms?: string[][];
  /** Ranks documents with a word just as it was typed above those with another form of it. Off if not set. */
  typed_words_first?: boolean;
  /** Requires every search, `searchIds`, and `complete` on this index to filter by its `customer` field. Off if not set. */
  require_customer_filter?: boolean;
}

/** A value to filter by. A date is text such as `"2026-03-01"`, or a `Date`. */
export type FieldValue = string | number | boolean | Date;

interface Conditions<V> {
  /** All of these, in a field with several values. */
  all?: readonly V[];
  /** None of these. Documents without a value pass. */
  not?: Several<V>;
  /** Whether the document has a value. */
  exists?: boolean;
}
interface Range<V> {
  /** The lowest value that passes. */
  min?: V;
  /** The highest value that passes. A date without a time is all of that day. */
  max?: V;
}

/** What a search can ask of one field: a value, a list of which one is enough, or an object, all of whose
 * members must hold. */
export type FieldFilter =
  | Several<FieldValue>
  | (Conditions<FieldValue> & Range<number | string | Date>);

type FilterOn<W> = "customer" extends W
  ? Several<number>
  : "number" extends W
    ? Several<number> | (Conditions<number> & Range<number>)
    : "date" extends W
      ? Several<string | Date> | (Conditions<string | Date> & Range<string | Date>)
      : Several<string | number | boolean> | Conditions<string | number | boolean>;

type IdFilter<Id extends DocId> = Several<Id> | { not?: Several<Id> };

/** Conditions by the names of your fields, such as `{ shop: 7, price: { max: 20 } }`. All must hold. Use `any` for OR groups and `all` to combine nested groups. */
export type Filter<L extends FieldList = FieldList> = IfKnown<
  L,
  { [N in NamesWith<L, FilterWord | "customer">]?: FilterOn<WordsOf<L[N]>> } & {
    [N in IdName<L>]?: IdFilter<IdOf<L>>;
  } & Omit<
      { any?: Filter<L>[]; all?: Filter<L>[] },
      NamesWith<L, FilterWord | "customer"> | IdName<L>
    >,
  Record<string, FieldFilter | Filter[] | undefined>
>;

/** How much a match counts, by the names of your fields. Those of one word share a weight. */
export type Weights<L extends FieldList = FieldList> = Partial<
  Record<
    | IfKnown<L, NamesWith<L, "title" | "heading" | "code" | "text" | "html">, string>
    | "title"
    | "heading"
    | "code"
    | "text",
    number
  >
>;

type SortName<L> = FilterName<L> | IfKnown<L, IdName<L>, string> | "id";
/** The name of a field, with `-` before it for the largest first. */
export type Sort<L extends FieldList = FieldList> = SortName<L> | `-${SortName<L>}` | "relevance";

type GroupFieldName<L> = IfKnown<L, NamesWith<L, FilterWord | "customer">, string>;
/** Collapse matching hits by a `filter`, `number`, `date`, or `customer` field. */
export type GroupBy<L extends FieldList = FieldList> =
  | GroupFieldName<L>
  | { field: GroupFieldName<L>; limit?: number };

/** What to count of a `filter`, `number` or `date`. A name alone counts its 10 most common values. */
export type Facet<L extends FieldList = FieldList> =
  | FilterName<L>
  /** The most common values: 10, or up to 1,000. */
  | { field: FilterName<L>; limit?: number }
  /** How many are below the first of these, between two of them, and from the last one on. */
  | { field: FilterName<L>; buckets: (number | string | Date)[] }
  /** One count for each period that has documents, for dates. */
  | {
      field: FilterName<L>;
      every: "hour" | "day" | "week" | "month" | "quarter" | "year";
      limit?: number;
    };

/** A value that a hit was sorted by. */
export type SortValue = string | number | boolean | null;

/** Field scope restriction for term, prefix, and infix queries. */
export type FieldMask = "all" | "title_and_code" | "title" | "heading" | "code" | "text";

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
  | {
      kind: "prefix";
      prefix: string;
      field_mask?: FieldMask;
      highlight?: boolean;
      prefer_exact?: boolean;
    }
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

/** What of a search depends on the fields. This and the others that do are no interfaces, so that the compiler
 * compares their members and an index with known fields can stand for any index. */
type FieldOptions<L extends FieldList> = {
  filter?: Filter<L>;
  weights?: Weights<L>;
  /**
   * Fields whose values are counted. The answer has them in `facets`. A count ignores the filter on its
   * own field, so that a page can offer the other brands next to the chosen one.
   */
  facets?: Facet<L>[];
  /**
   * The order of the hits, by a `filter`, `number` or `date`: `["price", "-created_at"]`, with `-` for the
   * largest first. Documents without a value come last. Equal ones come by relevance, or end with `"id"`.
   */
  sort?: Several<Sort<L>>;
  /**
   * Collapse matching hits by a `filter`, `number`, `date` or `customer` field, keeping up to `limit`
   * (1..=10, default 1) top-ranked hits per distinct group. `total_hits` reports the exact distinct
   * group count, and `offset`/`limit` paginate distinct groups.
   */
  group_by?: GroupBy<L>;
};

/** Options of a search. */
export type SimpleSearchOptions<L extends FieldList = FieldList> = FieldOptions<L> & SearchSettings;

interface SearchSettings {
  limit?: number;
  offset?: number;
  exclude_terms?: string[];
  need_exact_total?: boolean;
  /** The `next` of a page, for the page after it. Needs a `sort` that ends with `"id"`. */
  after?: SortValue[];
  enable_proximity_boost?: boolean;
  /** Adds `snippet` and `highlighted_title` to each hit. */
  highlight?: boolean;
  include_docs?: boolean;
  highlight_pre?: string;
  highlight_post?: string;
  /** HTML-escapes `&`, `<`, `>`, `"`, and `'` in document text inside `snippet` and `highlighted_title`,
   * leaving `highlight_pre`, `highlight_post`, and `...` untouched. On unless it is `false`. */
  highlight_escape_html?: boolean;
  /** The most characters of text in a snippet, from 24 to 4,096: 180 when left out. */
  snippet_chars?: number;
  explain?: boolean;
  /** Adds `profile` to the response: where the search spent its time. */
  profile?: boolean;
  /** Rare words, and words that no document has, also find words that are spelled much like them, ranked lower.
   * See `similar_words`. */
  allow_typos?: boolean;
  /** Whether documents that have a word just as it was typed come before those with another form of it. Without
   * it, the setting of the index decides. `true` needs an index with the setting. */
  typed_words_first?: boolean;
  /** Says how to spell a search with words that no document has. See `did_you_mean`. */
  suggest_spelling?: boolean;
  /**
   * Stop the search with an error after so many milliseconds: 2,000 when left out. `0` sets no limit. A server
   * has a limit of its own, and a search can ask it for less but not for more.
   */
  search_timeout_ms?: number;
  /** Refuses a query with a sign that has no effect, such as `@titel mug`, an open quote or `mug AND`. The error
   * says where it is and what to write. For searches that a program writes, not for what people type. */
  strict_syntax?: boolean;
  /** How adjacent words in a text search (`q`) combine when no `AND`/`OR` operator is written:
   * `"or"` (default) matches any word and ranks multi-word/close hits higher; `"and"` requires every word,
   * including tokens split on punctuation such as `foo-bar`. */
  default_operator?: DefaultOperator;
  /** Turns a trailing plain word of `q` (at least 2 letters, with no trailing space) into a prefix search
   * that still ranks exact/stemmed matches ahead of prefix-only matches. */
  prefix_last_term?: boolean;
  /** Opt in to searching `private` text fields (and including them in `include_docs` / `allow_typos` / `suggest_spelling`). */
  include_private?: boolean;
  /** Cancels an in-flight browser search without stopping the worker. Ignored by other clients. */
  signal?: AbortSignal;
}

/** How adjacent words in a text search (`q`) combine when no `AND`/`OR` operator is written. */
export type DefaultOperator = "or" | "and";

/** A structured search, as `searchStructured` and `POST /indexes/:name/search` take it. */
export type SearchRequest<L extends FieldList = FieldList> = FieldOptions<L> &
  Omit<SearchSettings, "strict_syntax" | "default_operator" | "prefix_last_term"> & {
    query: QueryKind;
  };

/** Options for `complete(q, opts)`. */
export type CompleteOptions<L extends FieldList = FieldList> = Pick<FieldOptions<L>, "filter"> & {
  /** How many completions to return: 5 when left out, 20 at most. */
  limit?: number;
  /** Opt in to completing words from `private` text fields as well. */
  include_private?: boolean;
  /** As for a search. */
  search_timeout_ms?: number;
  /** Cancels an in-flight browser completion without stopping the worker. Ignored by other clients. */
  signal?: AbortSignal;
};

/** Options for `searchIds(q, opts)`: all that decides which documents match, and `limit`. */
export type IdsOptions<L extends FieldList = FieldList> = Pick<FieldOptions<L>, "filter"> & {
  exclude_terms?: string[];
  /** A match only in fields of weight 0 does not count, as in a search. */
  weights?: Weights<L>;
  /** As for a search. See `similar_words`. */
  allow_typos?: boolean;
  /** As for a search as text. */
  strict_syntax?: boolean;
  /** As for a search as text (`"or"` or `"and"`). */
  default_operator?: DefaultOperator;
  /** As for a search as text. */
  prefix_last_term?: boolean;
  /** Opt in to matching `private` text fields. */
  include_private?: boolean;
  /** Return matching IDs ranked by descending relevance score together with a parallel `scores` array. */
  include_scores?: boolean;
  /** Same as in `search` (only allowed when `include_scores: true`). */
  typed_words_first?: boolean;
  /** Return no more than this. With fewer IDs than `total_hits`, you do not have all of them. */
  limit?: number;
  /** As for a search. */
  search_timeout_ms?: number;
  /** Cancels an in-flight browser ID search without stopping the worker. Ignored by other clients. */
  signal?: AbortSignal;
};

/** A structured search for `searchIds`, which has no snippets that could be marked. */
export type IdsQuery<Q = QueryKind> = Q extends QueryKind ? Omit<Q, "highlight"> : never;

/** The IDs of the documents that a search matches. Unranked unless `include_scores: true`. */
export interface MatchingIds<Id extends DocId = number> {
  /** Numbers in rising order (or ranked by descending score when `include_scores: true`). */
  ids: Id extends string ? string[] : Float64Array;
  /** Parallel BM25F relevance scores in descending order (present when `include_scores: true`). */
  scores?: number[];
  /** How many documents match. As many as there are `ids`, unless you set a `limit`. */
  total_hits: number;
  /** With `allow_typos: true`: the words that also found others, each with those. */
  similar_words?: SimilarWords[];
}

/** Per-term breakdown returned when `explain: true`. */
export interface TermExplain {
  term: string;
  idf: number;
  tf_title: number;
  tf_code: number;
  tf_text: number;
  tf_heading: number;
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
  /** The part of the text with the best matches, marked, when `highlight: true` is requested. */
  snippet?: string;
  /** The whole title, with its matches marked, when `highlight: true` is requested. */
  highlighted_title?: string;
  /** Populated when `include_docs: true` is requested. */
  doc?: D;
  /** Populated when `explain: true` is requested. */
  explanation?: ScoreExplain;
  /** Additional matching hits in the same group when `group_by.limit > 1`, ordered by rank. */
  group_hits?: SearchHit<D, Id>[];
  /** Total number of matching documents in this group when `group_by` is set. */
  group_total?: number;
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

/** Search response returned by all transports and `talonsearch/handler`. */
export interface SearchResponse<D = DocInput, Id extends DocId = number> {
  hits: SearchHit<D, Id>[];
  total_hits: number;
  /** With `facets`: what was counted, by the names of the fields. */
  facets?: Record<string, FieldCounts>;
  /**
   * After a full page of a `sort` that ends with `"id"`: what `after` takes for the next one, which can be
   * empty. Without `next` no page follows.
   */
  next?: SortValue[];
  /** Populated when `profile: true` is requested. */
  profile?: SearchProfile;
  /** With `allow_typos: true`: the words that also found others, each with those. */
  similar_words?: SimilarWords[];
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
  hits: (SearchHit<D, Id> & {
    index: string;
    group_hits?: (SearchHit<D, Id> & { index: string })[];
  })[];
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
  /** Fields that are only kept, so no search looks in them. */
  not_searched?: string[];
}

/** A word of the search, in lowercase, and the words like it that the search also looked for, the nearest first.
 * Two words that documents have as one, or one that they have as two, are one text with a space. */
export interface SimilarWords {
  word: string;
  similar: string[];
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
  avgdl_heading?: number;
  unique_stems: number;
  unique_surfaces: number;
  docstore_block_size?: number;
  /** Size of the documents before compression. */
  raw_bytes?: number;
}

/** Lifecycle state published by a single writer into `state.shm`. */
export type WriterHealthState = "unknown" | "ready" | "filling" | "stale";

/** Live process-session writer health/staleness metadata read from `state.shm` without HTTP or sockets. */
export interface WriterHealth {
  state: WriterHealthState;
  /** Unix epoch milliseconds when the writer last updated health or sent a heartbeat. */
  heartbeat_ms: number;
  /** Unix epoch milliseconds when the current writer session last completed a fill, comparison, timer sync, or applied CDC write (`0` before the first sync in this session). */
  last_sync_ms: number;
  /** Monotonic source LSN or replication cursor as a decimal string (`"0"` when unset, on timer sources, or during a refill) to avoid JS `> 2^53` rounding. */
  source_lsn: string;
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
  /** Present when the writer has published live health metadata into `state.shm`. */
  writer_health?: WriterHealth;
}

/** Response from `PUT /aliases/:name`. */
export interface AliasResponse {
  ok: boolean;
  alias: string;
  index: string;
  /** Target index the alias pointed to before this call, or `null` if newly created. */
  previous: string | null;
}

/** Stats returned by `TalonNativeIndex.stats()`. */
export interface NativeStatsResponse {
  schema: IndexSchema;
  /** All documents that a search can find, on disk and in memory. */
  documents: number;
  meta: SegmentMeta;
  l0_docs: number;
  segment_count: number;
  /** Present when the writer has published live health metadata into `state.shm`. */
  writer_health?: WriterHealth;
}

/** What `TalonBrowserIndex.stats()` resolves to. */
export interface BrowserStatsResponse {
  schema: IndexSchema;
  /** All documents that a search can find. */
  documents: number;
  /** How much memory the index has taken. It grows with the documents, and does not become less before
   * many are deleted. */
  memory_bytes: number;
}

/** Single entry in a `POST /indexes/:name/msearch` or native `msearch` batch. */
export type MultiSearchItem<L extends FieldList = FieldList> =
  | ({ q: string } & SimpleSearchOptions<L>)
  | SearchRequest<L>;

/** Single entry in a heterogeneous `POST /msearch` batch targeting its own index. */
export type MultiIndexSearchItem<L extends FieldList = FieldList> = MultiSearchItem<L> & {
  index: string;
};
