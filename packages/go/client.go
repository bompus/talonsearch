// Package talonsearch provides a zero-dependency pure-Go HTTP/1.1 client for talonsearchd
// over TCP or Unix domain sockets.
package talonsearch

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"reflect"
	"strconv"
	"strings"
	"time"
)

// TalonHttpError is returned when talonsearchd replies with a non-2xx HTTP status.
type TalonHttpError struct {
	Status int
	Code   string
	Body   string
	Msg    string
}

func (e *TalonHttpError) Error() string {
	return fmt.Sprintf("TalonSearch HTTP %d (%s): %s", e.Status, e.Code, e.Msg)
}

// Doc is a document in the engine's own fields. On an index created with Schema.Fields, pass your
// own structs or maps instead, and read results with GetInto and SearchHit.DecodeDoc.
type Doc struct {
	ID       uint64 `json:"id"`
	TenantID uint32 `json:"tenant_id,omitempty"`
	Category string `json:"category,omitempty"`
	Status   string `json:"status,omitempty"`
	Year     uint32 `json:"year,omitempty"`
	Code     string `json:"code,omitempty"`
	Title    string `json:"title,omitempty"`
	Body     string `json:"body,omitempty"`
}

// Schema configures stemming, field weights, and query-time synonyms.
type Schema struct {
	Stemmer           string     `json:"stemmer,omitempty"`
	WeightTitle       float32    `json:"weight_title,omitempty"`
	WeightCode        float32    `json:"weight_code,omitempty"`
	WeightBody        float32    `json:"weight_body,omitempty"`
	DocstoreBlockSize uint16     `json:"docstore_block_size,omitempty"`
	Synonyms          [][]string `json:"synonyms,omitempty"`
	// Fields maps your field names onto the engine's fields.
	Fields *FieldMap `json:"fields,omitempty"`
	// Stored lists extra fields kept with each document but not searched or filtered.
	Stored []string `json:"stored,omitempty"`
	// Filters names your fields to filter, count and sort by, each "text", "number", "date" or "boolean".
	Filters map[string]string `json:"filters,omitempty"`
	// DiskOrder has up to two names of Filters. Documents with the same value there are stored next to
	// each other, which makes filters on them faster.
	DiskOrder []string `json:"disk_order,omitempty"`
	// HTML lists your fields that hold HTML. The index has the text a reader sees: no tags, and
	// the sign for each name such as &amp;.
	HTML []string `json:"html,omitempty"`
	// IDType is "integer" (default) or "string", which accepts UUIDs and other text IDs.
	IDType string `json:"id_type,omitempty"`
	// UnknownFields is "error" (default), "ignore" or "store".
	UnknownFields string `json:"unknown_fields,omitempty"`
}

// Sources names the fields feeding one engine field.
type Sources []string

// UnmarshalJSON accepts a single name or an array of names.
func (s *Sources) UnmarshalJSON(b []byte) error {
	var one string
	if json.Unmarshal(b, &one) == nil {
		*s = Sources{one}
		return nil
	}
	return json.Unmarshal(b, (*[]string)(s))
}

// FieldMap maps your field names onto the engine's fields. Title, Code and Body can join several.
// An engine field left out keeps reading its own name.
type FieldMap struct {
	ID       string  `json:"id,omitempty"`
	Title    Sources `json:"title,omitempty"`
	Code     Sources `json:"code,omitempty"`
	Body     Sources `json:"body,omitempty"`
	TenantID string  `json:"tenant_id,omitempty"`
	Category string  `json:"category,omitempty"`
	Status   string  `json:"status,omitempty"`
	Year     string  `json:"year,omitempty"`
}

// FieldWeights overrides index-time per-field BM25F weights at query time.
type FieldWeights struct {
	Title float32 `json:"title"`
	Code  float32 `json:"code"`
	Body  float32 `json:"body"`
}

// FilterSpec narrows searches by tenant, status, category, and/or year range.
// A nil slice omits the filter; a non-nil empty slice (e.g. []uint32{}) serializes as []
// so TalonSearch fails closed with 0 hits rather than running unfiltered.
//
// A nil TenantID or TenantIDs means that no tenant was given, and the search covers every tenant.
// It cannot be told apart from a tenant that is missing by mistake. Where a tenant must be there,
// check the pointer first, or give the tenant in Fields, where a nil value is an error.
type FilterSpec struct {
	TenantID          *uint32  `json:"tenant_id,omitempty"`
	TenantIDs         []uint32 `json:"tenant_ids,omitempty"`
	Status            string   `json:"status,omitempty"`
	Statuses          []string `json:"statuses,omitempty"`
	ExcludeStatuses   []string `json:"exclude_statuses,omitempty"`
	Category          string   `json:"category,omitempty"`
	Categories        []string `json:"categories,omitempty"`
	ExcludeCategories []string `json:"exclude_categories,omitempty"`
	YearMin           *uint32  `json:"year_min,omitempty"`
	YearMax           *uint32  `json:"year_max,omitempty"`
	// Fields filters on your own field names: a value, a slice of values, map[string]any{"not": v},
	// or map[string]any{"min": a, "max": b} for years. A nil value for one of them, or for
	// "tenant_id" or "tenant_ids", is an error.
	Fields map[string]any `json:"-"`
}

// MarshalJSON preserves non-nil empty slices as JSON [] (fail-closed ACL) while omitting nil slices.
func (f FilterSpec) MarshalJSON() ([]byte, error) {
	type wireFilter struct {
		TenantID          *uint32   `json:"tenant_id,omitempty"`
		TenantIDs         *[]uint32 `json:"tenant_ids,omitempty"`
		Status            string    `json:"status,omitempty"`
		Statuses          *[]string `json:"statuses,omitempty"`
		ExcludeStatuses   *[]string `json:"exclude_statuses,omitempty"`
		Category          string    `json:"category,omitempty"`
		Categories        *[]string `json:"categories,omitempty"`
		ExcludeCategories *[]string `json:"exclude_categories,omitempty"`
		YearMin           *uint32   `json:"year_min,omitempty"`
		YearMax           *uint32   `json:"year_max,omitempty"`
	}
	w := wireFilter{
		TenantID: f.TenantID,
		Status:   f.Status,
		Category: f.Category,
		YearMin:  f.YearMin,
		YearMax:  f.YearMax,
	}
	if f.TenantIDs != nil {
		w.TenantIDs = &f.TenantIDs
	}
	if f.Statuses != nil {
		w.Statuses = &f.Statuses
	}
	if f.ExcludeStatuses != nil {
		w.ExcludeStatuses = &f.ExcludeStatuses
	}
	if f.Categories != nil {
		w.Categories = &f.Categories
	}
	if f.ExcludeCategories != nil {
		w.ExcludeCategories = &f.ExcludeCategories
	}
	raw, err := json.Marshal(w)
	if err != nil || len(f.Fields) == 0 {
		return raw, err
	}
	merged := map[string]any{}
	if err := json.Unmarshal(raw, &merged); err != nil {
		return nil, err
	}
	for k, v := range f.Fields {
		if _, dup := merged[k]; dup {
			return nil, fmt.Errorf("filter sets %q twice", k)
		}
		merged[k] = v
	}
	return json.Marshal(merged)
}

// SearchOptions controls query ranking, filtering, pagination, snippets, and hydration.
type SearchOptions struct {
	Limit          int           `json:"limit,omitempty"`
	Offset         int           `json:"offset,omitempty"`
	Filter         *FilterSpec   `json:"filter,omitempty"`
	ExcludeTerms   []string      `json:"exclude_terms,omitempty"`
	FieldWeights   *FieldWeights `json:"field_weights,omitempty"`
	SortBy         string        `json:"sort_by,omitempty"`
	NeedExactTotal bool          `json:"need_exact_total,omitempty"`
	NeedFacets     bool          `json:"need_facets,omitempty"`
	// Facets counts the values of fields in Schema.Filters. See SearchResponse.Counts.
	Facets []Facet `json:"facets,omitempty"`
	// Sort orders the hits by fields in Schema.Filters: "price", or "-price" for the largest first. Documents
	// without a value come last. "id" and "relevance" can only be the last one.
	Sort []string `json:"sort,omitempty"`
	// After is SearchResponse.Next of a page, for the page after it. Sort must end with "id".
	After                []json.RawMessage `json:"after,omitempty"`
	EnableProximityBoost *bool             `json:"enable_proximity_boost,omitempty"`
	// Highlight adds Snippet and HighlightedTitle to each hit.
	Highlight     bool   `json:"highlight,omitempty"`
	IncludeDocs   bool   `json:"include_docs,omitempty"`
	HighlightPre  string `json:"highlight_pre,omitempty"`
	HighlightPost string `json:"highlight_post,omitempty"`
	// SnippetChars is the most characters of text in a snippet, from 24 to 4096: 180 when it is 0.
	SnippetChars int  `json:"snippet_chars,omitempty"`
	Explain      bool `json:"explain,omitempty"`
	// Profile adds SearchResponse.Profile: where the search spent its time.
	Profile bool `json:"profile,omitempty"`
	// CorrectTypos takes words of six letters or more that no document has for near ones. See
	// SearchResponse.Corrected.
	CorrectTypos bool `json:"correct_typos,omitempty"`
	// SuggestSpelling leaves such words as they are, and says how to spell the search. See
	// SearchResponse.DidYouMean. Not together with CorrectTypos.
	SuggestSpelling bool `json:"suggest_spelling,omitempty"`
	// StrictSyntax refuses a query with a sign that has no effect, such as "@titel mug", an open quote or
	// "mug AND". The error says where it is and what to write. For searches that a program writes, not for
	// what people type.
	StrictSyntax bool `json:"strict_syntax,omitempty"`
	// SearchTimeoutMS stops the search with an error after so many milliseconds: 2,000 when it is nil. No limit
	// when it points to 0. A server has a limit of its own, and a search can ask it for less but not for more.
	SearchTimeoutMS *uint64 `json:"search_timeout_ms,omitempty"`
}

// Facet is what to count of a field in Schema.Filters. With only a Field, its 10 most common values.
type Facet struct {
	Field string `json:"field"`
	// Limit is how many values or periods to list, up to 1000.
	Limit int `json:"limit,omitempty"`
	// Buckets are the values that divide a number or date into ranges, in order.
	Buckets []any `json:"buckets,omitempty"`
	// Every counts dates by "hour", "day", "week", "month", "quarter" or "year".
	Every string `json:"every,omitempty"`
}

// FieldCounts is what a search counted of one field.
type FieldCounts struct {
	// Values has the most common first. It is nil for Buckets and Every.
	Values []ValueCount `json:"values,omitempty"`
	Ranges []RangeCount `json:"ranges,omitempty"`
	// Lowest and Highest are of all documents that the search found, for numbers and dates.
	Lowest  any `json:"lowest,omitempty"`
	Highest any `json:"highest,omitempty"`
	// LeftOut counts the values that are not listed, and the documents that have none of the listed ones.
	LeftOut struct {
		Values    uint64 `json:"values"`
		Documents uint64 `json:"documents"`
	} `json:"left_out"`
	// WithoutValue counts documents that have no value in the field.
	WithoutValue uint64 `json:"without_value"`
}

// ValueCount says how many documents have a value.
type ValueCount struct {
	Value any    `json:"value"`
	Count uint64 `json:"count"`
}

// RangeCount says how many documents have a value from From up to but not including To. A nil end is open.
type RangeCount struct {
	From  any    `json:"from,omitempty"`
	To    any    `json:"to,omitempty"`
	Count uint64 `json:"count"`
}

// CompleteOptions configures Complete.
type CompleteOptions struct {
	// Limit is how many completions to return: 5 when it is 0, and 20 at most.
	Limit  int         `json:"limit,omitempty"`
	Filter *FilterSpec `json:"filter,omitempty"`
	// SearchTimeoutMS does what it does in SearchOptions.
	SearchTimeoutMS *uint64 `json:"search_timeout_ms,omitempty"`
}

type completeRequest struct {
	Op string `json:"op,omitempty"`
	Q  string `json:"q"`
	CompleteOptions
}

func newCompleteRequest(op, query string, opts *CompleteOptions) completeRequest {
	req := completeRequest{Op: op, Q: query}
	if opts != nil {
		req.CompleteOptions = *opts
	}
	return req
}

// SearchHit is one ranked result returned by Search or MultiSearch.
type SearchHit struct {
	// Index is the name of the index that the hit is from. It is set by a search of several indexes.
	Index string
	// ID is the document's integer ID, or 0 on an index with string IDs.
	ID uint64
	// Key is the document's ID on an index with string IDs.
	Key   string
	Score float32
	// Snippet is the part of the body with the best matches, marked. It is set with Highlight.
	Snippet string
	// HighlightedTitle is the whole title, with its matches marked. It is set with Highlight.
	HighlightedTitle string
	// Doc is set with IncludeDocs. Fields you mapped to other names are only in RawDoc.
	Doc         *Doc
	RawDoc      json.RawMessage
	Explanation json.RawMessage
}

// UnmarshalJSON accepts integer and string IDs.
func (h *SearchHit) UnmarshalJSON(b []byte) error {
	var w struct {
		Index       string          `json:"index"`
		ID          json.RawMessage `json:"id"`
		Score       float32         `json:"score"`
		Snippet     string          `json:"snippet"`
		Title       string          `json:"highlighted_title"`
		Doc         json.RawMessage `json:"doc"`
		Explanation json.RawMessage `json:"explanation"`
	}
	if err := json.Unmarshal(b, &w); err != nil {
		return err
	}
	*h = SearchHit{Index: w.Index, Score: w.Score, Snippet: w.Snippet, HighlightedTitle: w.Title, RawDoc: w.Doc, Explanation: w.Explanation}
	if len(w.ID) > 0 && w.ID[0] == '"' {
		if err := json.Unmarshal(w.ID, &h.Key); err != nil {
			return err
		}
	} else if err := json.Unmarshal(w.ID, &h.ID); err != nil {
		return err
	}
	if len(w.Doc) > 0 {
		var d Doc
		if json.Unmarshal(w.Doc, &d) == nil {
			h.Doc = &d
		}
	}
	return nil
}

// MarshalJSON writes the hit in the shape the server sends.
func (h SearchHit) MarshalJSON() ([]byte, error) {
	w := struct {
		Index       string          `json:"index,omitempty"`
		ID          any             `json:"id"`
		Score       float32         `json:"score"`
		Snippet     string          `json:"snippet,omitempty"`
		Title       string          `json:"highlighted_title,omitempty"`
		Doc         any             `json:"doc,omitempty"`
		Explanation json.RawMessage `json:"explanation,omitempty"`
	}{Index: h.Index, ID: h.ID, Score: h.Score, Snippet: h.Snippet, Title: h.HighlightedTitle, Explanation: h.Explanation}
	if h.Key != "" {
		w.ID = h.Key
	}
	if len(h.RawDoc) > 0 {
		w.Doc = h.RawDoc
	} else if h.Doc != nil {
		w.Doc = h.Doc
	}
	return json.Marshal(w)
}

// DecodeDoc reads the hit's document into your own struct or map. It needs IncludeDocs.
func (h *SearchHit) DecodeDoc(out any) error {
	if len(h.RawDoc) == 0 {
		return errors.New("hit has no document; search with IncludeDocs")
	}
	return json.Unmarshal(h.RawDoc, out)
}

// SyncReport is the outcome of a sync.
type SyncReport struct {
	// Written counts documents added or changed.
	Written int `json:"written"`
	// Unchanged counts documents already stored with the same content.
	Unchanged int `json:"unchanged"`
	// Deleted counts documents removed because the sync did not include them.
	Deleted int `json:"deleted"`
}

// UpdateReport is the outcome of an update.
type UpdateReport struct {
	Count int `json:"count"`
	// Missing holds IDs with no stored document; an update never creates one.
	Missing []any `json:"missing"`
}

// SyncOptions configures Sync.
type SyncOptions struct {
	// Filter limits which documents may be deleted.
	Filter *FilterSpec
	// AllowEmpty lets a sync that received no documents delete everything in scope.
	AllowEmpty bool
}

const (
	maxBatchDocs  = 20_000
	maxBatchBytes = 16 * 1024 * 1024
	// The most that the server takes in one documents/get.
	maxGetDocs = 1000
)

// eachBatch marshals docs (one document, or a slice) into JSON arrays small enough for one request.
func eachBatch(docs any, send func(json.RawMessage) error) error {
	v := reflect.ValueOf(docs)
	for v.IsValid() && v.Kind() == reflect.Pointer && !v.IsNil() && v.Elem().Kind() == reflect.Slice {
		v = v.Elem()
	}
	if !v.IsValid() {
		return nil
	}
	n, at := 1, func(int) any { return docs }
	if v.Kind() == reflect.Slice || v.Kind() == reflect.Array {
		n, at = v.Len(), func(i int) any { return v.Index(i).Interface() }
	}
	var buf bytes.Buffer
	count := 0
	flush := func() error {
		if count == 0 {
			return nil
		}
		buf.WriteByte(']')
		err := send(append(json.RawMessage(nil), buf.Bytes()...))
		buf.Reset()
		count = 0
		return err
	}
	for i := 0; i < n; i++ {
		raw, err := json.Marshal(at(i))
		if err != nil {
			return err
		}
		if count >= maxBatchDocs || (count > 0 && buf.Len()+len(raw) > maxBatchBytes) {
			if err := flush(); err != nil {
				return err
			}
		}
		if count == 0 {
			buf.WriteByte('[')
		} else {
			buf.WriteByte(',')
		}
		buf.Write(raw)
		count++
	}
	return flush()
}

func idList(ids []any) ([]any, error) {
	for _, id := range ids {
		switch v := reflect.ValueOf(id); v.Kind() {
		case reflect.String, reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64:
		case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
			if v.Int() < 0 {
				return nil, fmt.Errorf("document ID %d is negative", v.Int())
			}
		default:
			return nil, fmt.Errorf("document ID must be an integer or a string, got %T", id)
		}
	}
	if ids == nil {
		ids = []any{}
	}
	return ids, nil
}

// SearchResponse is returned by Search and MultiSearch items.
type SearchResponse struct {
	Hits      []SearchHit     `json:"hits"`
	TotalHits uint64          `json:"total_hits"`
	Facets    json.RawMessage `json:"facets,omitempty"`
	// Counts is set with SearchOptions.Facets: what was counted, by the names of the fields.
	Counts map[string]FieldCounts `json:"counts,omitempty"`
	// Next is set after a full page of a SearchOptions.Sort that ends with "id". SearchOptions.After takes it for
	// the next page, which can be empty. Without it no page follows.
	Next []json.RawMessage `json:"next,omitempty"`
	// Profile is set with SearchOptions.Profile.
	Profile json.RawMessage `json:"profile,omitempty"`
	// Corrected is set with SearchOptions.CorrectTypos, when a word was taken for another one.
	Corrected []Correction `json:"corrected,omitempty"`
	// DidYouMean is set with SearchOptions.SuggestSpelling, when a word looks misspelled: the whole
	// search with such words replaced, to be searched for with the same filter.
	DidYouMean string `json:"did_you_mean,omitempty"`
	// NoHits is set with SearchOptions.Explain, when the search found nothing.
	NoHits *NoHits `json:"no_hits,omitempty"`
}

// NoHits says why a search found nothing. All counts are of documents that its filter allows.
type NoHits struct {
	// Reason is the likely one, in a sentence.
	Reason string `json:"reason"`
	// Documents is how many the filter allows.
	Documents uint64 `json:"documents"`
	// Words has the first 16 words or patterns of the search, and how many documents have each.
	Words []WordCount `json:"words"`
	// WithoutExcluded is how many documents the search finds without its excluded words, when it has any.
	WithoutExcluded *uint64 `json:"without_excluded,omitempty"`
	// Fields has your names of the fields that were searched.
	Fields []string `json:"fields"`
	// NotSearched has the fields that are only stored, so no search looks in them.
	NotSearched []string `json:"not_searched,omitempty"`
}

// WordCount is a word of a search and how many documents have it.
type WordCount struct {
	Word      string `json:"word"`
	Documents uint64 `json:"documents"`
}

// Correction is a word of the search, in lowercase, that no document has, and what it was taken for.
type Correction struct {
	Word     string `json:"word"`
	TakenFor string `json:"taken_for"`
}

// SegmentMeta reports aggregate corpus metrics for an index.
type SegmentMeta struct {
	DocCount          uint32  `json:"doc_count"`
	AvgdlTitle        float32 `json:"avgdl_title"`
	AvgdlCode         float32 `json:"avgdl_code"`
	AvgdlBody         float32 `json:"avgdl_body"`
	UniqueStems       uint32  `json:"unique_stems"`
	UniqueSurfaces    uint32  `json:"unique_surfaces"`
	DocstoreBlockSize uint16  `json:"docstore_block_size,omitempty"`
}

// HealthResponse is returned by GET /health.
type HealthResponse struct {
	OK      bool     `json:"ok"`
	Version string   `json:"version"`
	Indexes []string `json:"indexes"`
	// Stale names indexes that may be behind the database they follow.
	Stale []string `json:"stale,omitempty"`
	// Upgrading names indexes of an earlier version that are being built again.
	Upgrading []string `json:"upgrading,omitempty"`
	// Outdated names those that this server does not build again, as it only reads, or could not.
	Outdated []string `json:"outdated,omitempty"`
}

// StatsResponse is returned by GET /indexes/:name/stats.
type StatsResponse struct {
	OK     bool        `json:"ok"`
	Name   string      `json:"name"`
	Schema Schema      `json:"schema"`
	Meta   SegmentMeta `json:"meta"`
	// Documents counts all that a search can find, on disk and in memory.
	Documents    int `json:"documents"`
	L0Docs       int `json:"l0_docs"`
	SegmentCount int `json:"segment_count"`
}

// CreateIndexOptions configures POST /indexes/:name.
type CreateIndexOptions struct {
	Schema    *Schema `json:"schema,omitempty"`
	JSONLPath string  `json:"jsonl_path,omitempty"`
	Threads   int     `json:"threads,omitempty"`
}

// MultiSearchItem represents one query inside POST /indexes/:name/msearch.
type MultiSearchItem struct {
	Q string `json:"q,omitempty"`
	SearchOptions
}

// MultiSearchResponse is returned by MultiSearch.
type MultiSearchResponse struct {
	Results []SearchResponse `json:"results"`
}

// ClientOption configures a TalonSearch HTTP/UDS Client.
type ClientOption func(*clientConfig)

type clientConfig struct {
	unixSocket string
	timeout    time.Duration
	headers    http.Header
	httpClient *http.Client
}

// WithUnixSocket connects to talonsearchd over a local Unix domain socket.
func WithUnixSocket(socketPath string) ClientOption {
	return func(c *clientConfig) { c.unixSocket = socketPath }
}

// WithTimeout sets the per-request HTTP timeout (default 10s).
func WithTimeout(d time.Duration) ClientOption {
	return func(c *clientConfig) { c.timeout = d }
}

// WithHeader adds a default HTTP header sent on every request.
func WithHeader(key, value string) ClientOption {
	return func(c *clientConfig) {
		if c.headers == nil {
			c.headers = make(http.Header)
		}
		c.headers.Set(key, value)
	}
}

// WithHTTPClient supplies a custom *http.Client.
func WithHTTPClient(hc *http.Client) ClientOption {
	return func(c *clientConfig) { c.httpClient = hc }
}

// TalonHttpClient is a concurrency-safe, keep-alive HTTP/1.1 client for talonsearchd.
type TalonHttpClient struct {
	baseURL string
	http    *http.Client
	headers http.Header
}

// NewTalonHttpClient creates a TalonHttpClient targeting baseURL (e.g. "http://127.0.0.1:7700").
// When WithUnixSocket is set, baseURL defaults to "http://localhost" if empty.
func NewTalonHttpClient(baseURL string, opts ...ClientOption) *TalonHttpClient {
	cfg := clientConfig{timeout: 10 * time.Second}
	for _, opt := range opts {
		if opt != nil {
			opt(&cfg)
		}
	}
	if baseURL == "" {
		if cfg.unixSocket != "" {
			baseURL = "http://localhost"
		} else {
			baseURL = "http://127.0.0.1:7700"
		}
	}
	hc := cfg.httpClient
	if hc == nil {
		tr := &http.Transport{
			MaxIdleConns:        64,
			MaxIdleConnsPerHost: 64,
			IdleConnTimeout:     90 * time.Second,
		}
		if cfg.unixSocket != "" {
			sock := cfg.unixSocket
			dialer := &net.Dialer{Timeout: cfg.timeout}
			tr.DialContext = func(ctx context.Context, _, _ string) (net.Conn, error) {
				return dialer.DialContext(ctx, "unix", sock)
			}
		}
		hc = &http.Client{Transport: tr, Timeout: cfg.timeout}
	}
	return &TalonHttpClient{
		baseURL: strings.TrimRight(baseURL, "/"),
		http:    hc,
		headers: cfg.headers,
	}
}

// Close closes idle keep-alive connections held by the client transport.
func (c *TalonHttpClient) Close() {
	c.http.CloseIdleConnections()
}

func (c *TalonHttpClient) Health(ctx context.Context) (*HealthResponse, error) {
	var out HealthResponse
	if err := c.doJSON(ctx, http.MethodGet, "/health", nil, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (c *TalonHttpClient) ListIndexes(ctx context.Context) ([]string, error) {
	var out []string
	if err := c.doJSON(ctx, http.MethodGet, "/indexes", nil, &out); err != nil {
		return nil, err
	}
	return out, nil
}

func (c *TalonHttpClient) CreateIndex(ctx context.Context, name string, opts *CreateIndexOptions) (*SegmentMeta, error) {
	var body any = struct{}{}
	if opts != nil {
		body = opts
	}
	var out struct {
		OK   bool        `json:"ok"`
		Meta SegmentMeta `json:"meta"`
	}
	if err := c.doJSON(ctx, http.MethodPost, "/indexes/"+url.PathEscape(name), body, &out); err != nil {
		return nil, err
	}
	return &out.Meta, nil
}

func (c *TalonHttpClient) DeleteIndex(ctx context.Context, name string) error {
	return c.doJSON(ctx, http.MethodDelete, "/indexes/"+url.PathEscape(name), nil, nil)
}

func (c *TalonHttpClient) Stats(ctx context.Context, name string) (*StatsResponse, error) {
	var out StatsResponse
	if err := c.doJSON(ctx, http.MethodGet, "/indexes/"+url.PathEscape(name)+"/stats", nil, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (c *TalonHttpClient) Search(ctx context.Context, index, query string, opts *SearchOptions) (*SearchResponse, error) {
	payload := struct {
		Q string `json:"q"`
		SearchOptions
	}{Q: query}
	if opts != nil {
		payload.SearchOptions = *opts
	}
	var out SearchResponse
	if err := c.doJSON(ctx, http.MethodPost, "/indexes/"+url.PathEscape(index)+"/search", payload, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// SearchStructured executes a structured `SearchRequest` object (`{"query": {"kind": ...}, ...}`).
// The kind "combined" puts queries of any kind together, in its lists "all", "any", "none" and "prefer".
func (c *TalonHttpClient) SearchStructured(ctx context.Context, index string, request map[string]any) (*SearchResponse, error) {
	var out SearchResponse
	if err := c.doJSON(ctx, http.MethodPost, "/indexes/"+url.PathEscape(index)+"/search", request, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (c *TalonHttpClient) MultiSearch(ctx context.Context, index string, items []MultiSearchItem) (*MultiSearchResponse, error) {
	if items == nil {
		items = []MultiSearchItem{}
	}
	payload := struct {
		Requests []MultiSearchItem `json:"requests"`
	}{Requests: items}
	var out MultiSearchResponse
	if err := c.doJSON(ctx, http.MethodPost, "/indexes/"+url.PathEscape(index)+"/msearch", payload, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// Complete completes the last word of a search while someone types it: "annual le" to
// "annual leave". It returns whole searches, the best first.
func (c *TalonHttpClient) Complete(ctx context.Context, index, query string, opts *CompleteOptions) ([]string, error) {
	var out struct {
		Completions []string `json:"completions"`
	}
	err := c.doJSON(ctx, http.MethodPost, indexRoute(index, "complete"), newCompleteRequest("", query, opts), &out)
	return out.Completions, err
}

func indexRoute(index, rest string) string {
	return "/indexes/" + url.PathEscape(index) + "/" + rest
}

// Upsert adds or replaces documents: one struct or map, or a slice of them. It returns how many
// were written. Large slices are sent in batches, so an error partway leaves earlier batches written.
func (c *TalonHttpClient) Upsert(ctx context.Context, index string, docs any) (int, error) {
	total := 0
	err := eachBatch(docs, func(batch json.RawMessage) error {
		var out struct {
			Count int `json:"count"`
		}
		err := c.doJSON(ctx, http.MethodPost, indexRoute(index, "documents"), batch, &out)
		total += out.Count
		return err
	})
	return total, err
}

// Update changes only the given fields of one document. It reports false when the document does
// not exist. changes is a map or a struct whose unset fields are omitted from its JSON.
func (c *TalonHttpClient) Update(ctx context.Context, index string, id, changes any) (bool, error) {
	if _, err := idList([]any{id}); err != nil {
		return false, err
	}
	route := indexRoute(index, "documents/"+url.PathEscape(fmt.Sprint(id)))
	err := c.doJSON(ctx, http.MethodPatch, route, changes, nil)
	var he *TalonHttpError
	if errors.As(err, &he) && he.Code == "document_not_found" {
		return false, nil
	}
	return err == nil, err
}

// UpdateMany changes only the fields present in each document. Every document carries its ID.
func (c *TalonHttpClient) UpdateMany(ctx context.Context, index string, docs any) (*UpdateReport, error) {
	total := &UpdateReport{}
	err := eachBatch(docs, func(batch json.RawMessage) error {
		var out UpdateReport
		err := c.doJSON(ctx, http.MethodPatch, indexRoute(index, "documents"), batch, &out)
		total.Count += out.Count
		total.Missing = append(total.Missing, out.Missing...)
		return err
	})
	return total, err
}

// Sync makes the index match docs exactly: it writes what changed and deletes what is missing.
// Nothing is deleted unless every document arrives, and an empty input is refused unless
// AllowEmpty. Use BeginSync to stream documents from a cursor.
func (c *TalonHttpClient) Sync(ctx context.Context, index string, docs any, opts *SyncOptions) (*SyncReport, error) {
	if opts == nil {
		opts = &SyncOptions{}
	}
	s, err := c.BeginSync(ctx, index, opts.Filter)
	if err != nil {
		return nil, err
	}
	if err := s.Put(ctx, docs); err != nil {
		_ = s.Abort(context.WithoutCancel(ctx))
		return nil, err
	}
	report, err := s.Commit(ctx, opts.AllowEmpty)
	if err != nil {
		_ = s.Abort(context.WithoutCancel(ctx))
	}
	return report, err
}

// SyncSession is an open sync: call Put as often as needed, then Commit.
type SyncSession struct {
	client *TalonHttpClient
	route  string
}

// checkSyncFilter refuses a filter with nothing set, which would let the sync delete everything.
func checkSyncFilter(filter *FilterSpec) error {
	b, err := json.Marshal(filter)
	if err == nil && string(b) == "{}" {
		err = errors.New("sync filter is empty; pass nil to cover the whole index")
	}
	return err
}

// BeginSync starts a sync. filter, when set, limits which documents may be deleted.
func (c *TalonHttpClient) BeginSync(ctx context.Context, index string, filter *FilterSpec) (*SyncSession, error) {
	var out struct {
		SyncID string `json:"sync_id"`
	}
	body := map[string]any{}
	if filter != nil {
		if err := checkSyncFilter(filter); err != nil {
			return nil, err
		}
		body["filter"] = filter
	}
	if err := c.doJSON(ctx, http.MethodPost, indexRoute(index, "sync"), body, &out); err != nil {
		return nil, err
	}
	return &SyncSession{client: c, route: indexRoute(index, "sync/"+out.SyncID)}, nil
}

// Put adds documents to the sync. After an error, send the same documents again or call Abort:
// Commit deletes what it did not receive.
func (s *SyncSession) Put(ctx context.Context, docs any) error {
	return eachBatch(docs, func(batch json.RawMessage) error {
		return s.client.doJSON(ctx, http.MethodPost, s.route, batch, nil)
	})
}

// Commit deletes the documents that were not sent and closes the sync.
func (s *SyncSession) Commit(ctx context.Context, allowEmpty bool) (*SyncReport, error) {
	var out SyncReport
	body := map[string]any{"allow_empty": allowEmpty}
	if err := s.client.doJSON(ctx, http.MethodPost, s.route+"/commit", body, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// Abort closes the sync without deleting anything. Documents already sent stay written.
func (s *SyncSession) Abort(ctx context.Context) error {
	return s.client.doJSON(ctx, http.MethodDelete, s.route, nil, nil)
}

// GetDoc returns (nil, nil) when the document does not exist or has been deleted.
func (c *TalonHttpClient) GetDoc(ctx context.Context, index string, id uint64) (*Doc, error) {
	var out Doc
	found, err := c.GetInto(ctx, index, id, &out)
	if !found {
		return nil, err
	}
	return &out, nil
}

// GetInto reads a document into your own struct or map. It reports false when there is none.
func (c *TalonHttpClient) GetInto(ctx context.Context, index string, id, out any) (bool, error) {
	if _, err := idList([]any{id}); err != nil {
		return false, err
	}
	route := indexRoute(index, "documents/"+url.PathEscape(fmt.Sprint(id)))
	err := c.doJSON(ctx, http.MethodGet, route, nil, out)
	var he *TalonHttpError
	if errors.As(err, &he) && he.Status == http.StatusNotFound && he.Code == "document_not_found" {
		return false, nil
	}
	return err == nil, err
}

// GetDocs returns one entry per ID, nil where there is no document. It asks for more than 1,000
// documents, or for very large ones, in several requests.
func (c *TalonHttpClient) GetDocs(ctx context.Context, index string, ids []uint64) ([]*Doc, error) {
	docs := make([]*Doc, 0, len(ids))
	for {
		some := ids[:min(len(ids), maxGetDocs)]
		got, err := c.getSomeDocs(ctx, index, some)
		if err != nil {
			return nil, err
		}
		docs = append(docs, got...)
		if ids = ids[len(some):]; len(ids) == 0 {
			return docs, nil
		}
	}
}

func (c *TalonHttpClient) getSomeDocs(ctx context.Context, index string, ids []uint64) ([]*Doc, error) {
	if ids == nil {
		ids = []uint64{}
	}
	var out struct {
		Docs []*Doc `json:"docs"`
	}
	err := c.doJSON(ctx, http.MethodPost, indexRoute(index, "documents/get"), map[string]any{"ids": ids}, &out)
	var he *TalonHttpError
	if len(ids) < 2 || !errors.As(err, &he) || he.Code != "answer_too_large" {
		return out.Docs, err
	}
	half := len(ids) / 2
	first, err := c.getSomeDocs(ctx, index, ids[:half])
	if err != nil {
		return nil, err
	}
	rest, err := c.getSomeDocs(ctx, index, ids[half:])
	return append(first, rest...), err
}

// Delete removes documents by ID (integers or strings) and ignores IDs that are not stored.
func (c *TalonHttpClient) Delete(ctx context.Context, index string, ids ...any) error {
	list, err := idList(ids)
	if err != nil {
		return err
	}
	return c.doJSON(ctx, http.MethodDelete, indexRoute(index, "documents"), map[string]any{"ids": list}, nil)
}

// Persist returns once every write that finished before the call survives a power loss.
func (c *TalonHttpClient) Persist(ctx context.Context, index string) error {
	return c.doJSON(ctx, http.MethodPost, indexRoute(index, "persist"), struct{}{}, nil)
}

func (c *TalonHttpClient) Flush(ctx context.Context, index string, threads int) (*SegmentMeta, error) {
	return c.maintain(ctx, indexRoute(index, "flush"), threads)
}

func (c *TalonHttpClient) Compact(ctx context.Context, index string, threads int) (*SegmentMeta, error) {
	return c.maintain(ctx, indexRoute(index, "compact"), threads)
}

func (c *TalonHttpClient) maintain(ctx context.Context, route string, threads int) (*SegmentMeta, error) {
	body := map[string]any{}
	if threads > 0 {
		body["threads"] = threads
	}
	var out struct {
		Meta SegmentMeta `json:"meta"`
	}
	if err := c.doJSON(ctx, http.MethodPost, route, body, &out); err != nil {
		return nil, err
	}
	return &out.Meta, nil
}

func (c *TalonHttpClient) doJSON(ctx context.Context, method, route string, reqBody, out any) error {
	body, _, err := c.send(ctx, method, route, reqBody, "application/json")
	if err == nil && out != nil && len(body) > 0 {
		return json.Unmarshal(body, out)
	}
	return err
}

// send returns the body of a good answer and its type.
func (c *TalonHttpClient) send(ctx context.Context, method, route string, reqBody any, accept string) ([]byte, string, error) {
	var reader io.Reader
	if reqBody != nil {
		raw, err := json.Marshal(reqBody)
		if err != nil {
			return nil, "", err
		}
		reader = bytes.NewReader(raw)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.baseURL+route, reader)
	if err != nil {
		return nil, "", err
	}
	req.Header.Set("Accept", accept)
	if reqBody != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	for k, vals := range c.headers {
		for _, v := range vals {
			req.Header.Add(k, v)
		}
	}
	resp, err := c.http.Do(req)
	if err != nil {
		return nil, "", err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		return nil, "", err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		var errBody struct {
			Code  string `json:"code"`
			Error string `json:"error"`
		}
		_ = json.Unmarshal(body, &errBody)
		code := errBody.Code
		if code == "" {
			code = "http_" + strconv.Itoa(resp.StatusCode)
		}
		msg := errBody.Error
		if msg == "" {
			msg = string(body)
			if len(msg) > 1000 {
				msg = msg[:1000]
			}
		}
		return nil, "", &TalonHttpError{Status: resp.StatusCode, Code: code, Body: string(body), Msg: msg}
	}
	return body, resp.Header.Get("Content-Type"), nil
}
