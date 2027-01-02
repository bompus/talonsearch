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
	"slices"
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

// Doc is a document of an index without settings. On an index created with Schema.Fields, pass your own
// structs or maps instead, and read results with GetInto and SearchHit.DecodeDoc.
type Doc struct {
	ID    uint64 `json:"id"`
	Title string `json:"title,omitempty"`
	Body  string `json:"body,omitempty"`
}

// Schema has the settings of an index.
type Schema struct {
	// Fields says what each field of your documents is. Without it, documents have an id, a title and a body.
	Fields Fields `json:"fields,omitempty"`
	// Language is the one whose word endings a search ignores: "english" when it is empty, "none" for none.
	Language string `json:"language,omitempty"`
	// Synonyms are groups of words that a search takes for each other.
	Synonyms [][]string `json:"synonyms,omitempty"`
	// TypedWordsFirst ranks documents with a word just as it was typed above those with another form of it.
	TypedWordsFirst bool `json:"typed_words_first,omitempty"`
	// RequireCustomerFilter requires every search, searchIds, and complete on this index to filter by its customer field.
	RequireCustomerFilter bool `json:"require_customer_filter,omitempty"`
}

// Fields lists the fields of your documents. Similar documents lie next to each other on disk, by the first
// "filter" and then the first "number" or "date", which makes filters by these faster.
type Fields []Field

// Field is one field of your documents.
type Field struct {
	Name string
	// Is has one or more of the words id, text_id, title, code, text, html, customer, filter, number, date
	// and keep, such as "text filter".
	Is string
	// Weight is how much a match counts, above 0. When it is nil, that depends on the word.
	Weight *float64
}

type weighted struct {
	Is     string   `json:"is"`
	Weight *float64 `json:"weight,omitempty"`
}

// MarshalJSON writes an object, in the order of the list.
func (f Fields) MarshalJSON() ([]byte, error) {
	buf := []byte{'{'}
	for i, field := range f {
		var is any = field.Is
		if field.Weight != nil {
			is = weighted{field.Is, field.Weight}
		}
		name, err := json.Marshal(field.Name)
		if err != nil {
			return nil, err
		}
		value, err := json.Marshal(is)
		if err != nil {
			return nil, err
		}
		if i > 0 {
			buf = append(buf, ',')
		}
		buf = append(append(append(buf, name...), ':'), value...)
	}
	return append(buf, '}'), nil
}

// UnmarshalJSON reads an object and keeps the order of its names.
func (f *Fields) UnmarshalJSON(b []byte) error {
	if string(b) == "null" {
		return nil
	}
	dec := json.NewDecoder(bytes.NewReader(b))
	if start, err := dec.Token(); err != nil || start != json.Delim('{') {
		return fmt.Errorf("fields must be an object, got %s", b)
	}
	*f = Fields{}
	for dec.More() {
		name, err := dec.Token()
		if err != nil {
			return err
		}
		var raw json.RawMessage
		if err := dec.Decode(&raw); err != nil {
			return err
		}
		var w weighted
		if raw[0] == '{' {
			err = json.Unmarshal(raw, &w)
		} else {
			err = json.Unmarshal(raw, &w.Is)
		}
		if err != nil {
			return err
		}
		*f = append(*f, Field{fmt.Sprint(name), w.Is, w.Weight})
	}
	return nil
}

// with returns the name of the field that has this word.
func (f Fields) with(word string) string {
	for _, field := range f {
		if slices.Contains(strings.Fields(field.Is), word) {
			return field.Name
		}
	}
	return ""
}

// Filter narrows a search by the names of your fields. Each can have a value, a slice of which one is enough,
// or a map[string]any with "all", "not" and "exists", and for numbers and dates "min" and "max". A nil value is an
// error, so a customer that is missing by mistake never means all of them.
type Filter map[string]any

// SearchOptions controls query ranking, filtering, pagination, snippets, and hydration.
type SearchOptions struct {
	Limit        int      `json:"limit,omitempty"`
	Offset       int      `json:"offset,omitempty"`
	Filter       Filter   `json:"filter,omitempty"`
	ExcludeTerms []string `json:"exclude_terms,omitempty"`
	// Weights is how much a match counts, by the names of your fields.
	Weights        map[string]float64 `json:"weights,omitempty"`
	NeedExactTotal bool               `json:"need_exact_total,omitempty"`
	// Facets counts the values of a "filter", "number" or "date". See SearchResponse.Facets.
	Facets []Facet `json:"facets,omitempty"`
	// Sort orders the hits by a "filter", "number" or "date": "price", or "-price" for the largest first. Documents
	// without a value come last. "id" and "relevance" can only be the last one.
	Sort []string `json:"sort,omitempty"`
	// After is SearchResponse.Next of a page, for the page after it. Sort must end with "id".
	After []json.RawMessage `json:"after,omitempty"`
	// GroupBy collapses matching hits by a "filter", "number", "date" or "customer" field,
	// keeping up to Limit (1 to 10, default 1) top-ranked hits per distinct group.
	GroupBy              *GroupBy `json:"group_by,omitempty"`
	EnableProximityBoost *bool    `json:"enable_proximity_boost,omitempty"`
	// Highlight adds Snippet and HighlightedTitle to each hit.
	Highlight     bool   `json:"highlight,omitempty"`
	IncludeDocs   bool   `json:"include_docs,omitempty"`
	HighlightPre  string `json:"highlight_pre,omitempty"`
	HighlightPost string `json:"highlight_post,omitempty"`
	// HighlightEscapeHTML HTML-escapes &, <, >, ", and ' in document text inside Snippet and
	// HighlightedTitle while leaving HighlightPre, HighlightPost, and "..." untouched. On when it is nil.
	HighlightEscapeHTML *bool `json:"highlight_escape_html,omitempty"`
	// SnippetChars is the most characters of text in a snippet, from 24 to 4096: 180 when it is 0.
	SnippetChars int  `json:"snippet_chars,omitempty"`
	Explain      bool `json:"explain,omitempty"`
	// Profile adds SearchResponse.Profile: where the search spent its time.
	Profile bool `json:"profile,omitempty"`
	// AllowTypos lets rare words, and words that no document has, also find words that are spelled much like
	// them, ranked lower. See SearchResponse.SimilarWords.
	AllowTypos bool `json:"allow_typos,omitempty"`
	// TypedWordsFirst says whether documents that have a word just as it was typed come before those with another
	// form of it. When it is nil, Schema.TypedWordsFirst of the index decides. true needs an index with it.
	TypedWordsFirst *bool `json:"typed_words_first,omitempty"`
	// SuggestSpelling says how to spell a search with words that no document has. See SearchResponse.DidYouMean.
	SuggestSpelling bool `json:"suggest_spelling,omitempty"`
	// StrictSyntax refuses a query with a sign that has no effect, such as "@titel mug", an open quote or
	// "mug AND". The error says where it is and what to write. For searches that a program writes, not for
	// what people type.
	StrictSyntax bool `json:"strict_syntax,omitempty"`
	// DefaultOperator controls how adjacent words in a text query combine when no AND/OR is written ("or" or "and").
	DefaultOperator string `json:"default_operator,omitempty"`
	// PrefixLastTerm turns a trailing plain word (at least 2 letters, no trailing space) into a prefix search
	// that still ranks exact/stemmed matches ahead of prefix-only matches.
	PrefixLastTerm bool `json:"prefix_last_term,omitempty"`
	// IncludePrivate opts in to searching `private` text fields and returning them in include_docs.
	IncludePrivate bool `json:"include_private,omitempty"`
	// SearchTimeoutMS stops the search with an error after so many milliseconds: 2,000 when it is nil. No limit
	// when it points to 0. A server has a limit of its own, and a search can ask it for less but not for more.
	SearchTimeoutMS *uint64 `json:"search_timeout_ms,omitempty"`
}

// GroupBy collapses matching hits by a "filter", "number", "date" or "customer" field.
type GroupBy struct {
	Field string `json:"field"`
	// Limit is the number of hits kept per group (1 to 10, default 1).
	Limit int `json:"limit,omitempty"`
}

// Facet is what to count of one field. With only a Field, its 10 most common values.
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
	Limit  int    `json:"limit,omitempty"`
	Filter Filter `json:"filter,omitempty"`
	// IncludePrivate opts in to completing words from `private` text fields as well.
	IncludePrivate bool `json:"include_private,omitempty"`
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
	// ID is the document's ID, or 0 on an index with text IDs.
	ID uint64
	// Key is the document's ID on an index with text IDs.
	Key   string
	Score float32
	// Snippet is the part of the text with the best matches, marked. It is set with Highlight.
	Snippet string
	// HighlightedTitle is the whole title, with its matches marked. It is set with Highlight.
	HighlightedTitle string
	// Doc is set with IncludeDocs. Fields other than id, title and body are only in RawDoc.
	Doc         *Doc
	RawDoc      json.RawMessage
	Explanation json.RawMessage
	// GroupHits holds additional matching hits in the same group when GroupBy.Limit > 1.
	GroupHits []SearchHit
	// GroupTotal is the total number of matching documents in this group when GroupBy is set.
	GroupTotal uint64
}

type hitFields struct {
	Index       string          `json:"index"`
	ID          json.RawMessage `json:"id"`
	Score       float32         `json:"score"`
	Snippet     string          `json:"snippet"`
	Title       string          `json:"highlighted_title"`
	Doc         json.RawMessage `json:"doc"`
	Explanation json.RawMessage `json:"explanation"`
	GroupHits   []hitFields     `json:"group_hits"`
	GroupTotal  uint64          `json:"group_total"`
}

// UnmarshalJSON accepts integer and string IDs.
func (h *SearchHit) UnmarshalJSON(b []byte) error {
	var w hitFields
	if err := json.Unmarshal(b, &w); err != nil {
		return err
	}
	return h.set(w)
}

func (h *SearchHit) set(w hitFields) error {
	*h = SearchHit{Index: w.Index, Score: w.Score, Snippet: w.Snippet, HighlightedTitle: w.Title, RawDoc: w.Doc, Explanation: w.Explanation, GroupTotal: w.GroupTotal}
	if len(w.ID) > 0 && w.ID[0] == '"' {
		if err := json.Unmarshal(w.ID, &h.Key); err != nil {
			return err
		}
	} else if id, err := strconv.ParseUint(string(w.ID), 10, 64); err == nil {
		h.ID = id
	} else if err := json.Unmarshal(w.ID, &h.ID); err != nil {
		return err
	}
	if len(w.Doc) > 0 {
		var d Doc
		if json.Unmarshal(w.Doc, &d) == nil {
			h.Doc = &d
		}
	}
	if len(w.GroupHits) > 0 {
		h.GroupHits = make([]SearchHit, len(w.GroupHits))
		for i := range w.GroupHits {
			if err := h.GroupHits[i].set(w.GroupHits[i]); err != nil {
				return err
			}
		}
	}
	return nil
}

// Decode a whole page in one pass. Each hit still keeps the original document
// alongside its typed fields. The public decoder also handles individual hits.
type searchPage struct {
	SearchResponse
	Hits pageHits `json:"hits"`
}

type pageHits []SearchHit

func (hits *pageHits) UnmarshalJSON(b []byte) error {
	var fields []hitFields
	if err := json.Unmarshal(b, &fields); err != nil {
		return err
	}
	if fields == nil {
		*hits = nil
		return nil
	}
	out := make([]SearchHit, len(fields))
	for i := range fields {
		if err := out[i].set(fields[i]); err != nil {
			return err
		}
	}
	*hits = out
	return nil
}

func (p *searchPage) result() *SearchResponse {
	if p == nil {
		return nil
	}
	p.SearchResponse.Hits = p.Hits
	return &p.SearchResponse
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
		GroupHits   []SearchHit     `json:"group_hits,omitempty"`
		GroupTotal  uint64          `json:"group_total,omitempty"`
	}{Index: h.Index, ID: h.ID, Score: h.Score, Snippet: h.Snippet, Title: h.HighlightedTitle, Explanation: h.Explanation, GroupHits: h.GroupHits, GroupTotal: h.GroupTotal}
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
	Filter Filter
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
// send must finish reading the batch before it returns. Both clients marshal it into their own request bytes.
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
		err := send(buf.Bytes())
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
	Hits      []SearchHit `json:"hits"`
	TotalHits uint64      `json:"total_hits"`
	// Facets is set with SearchOptions.Facets: what was counted, by the names of the fields.
	Facets map[string]FieldCounts `json:"facets,omitempty"`
	// Next is set after a full page of a SearchOptions.Sort that ends with "id". SearchOptions.After takes it for
	// the next page, which can be empty. Without it no page follows.
	Next []json.RawMessage `json:"next,omitempty"`
	// Profile is set with SearchOptions.Profile.
	Profile json.RawMessage `json:"profile,omitempty"`
	// SimilarWords is set with SearchOptions.AllowTypos, when a word also found others.
	SimilarWords []SimilarWords `json:"similar_words,omitempty"`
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
	// NotSearched has the fields that are only kept, so no search looks in them.
	NotSearched []string `json:"not_searched,omitempty"`
}

// WordCount is a word of a search and how many documents have it.
type WordCount struct {
	Word      string `json:"word"`
	Documents uint64 `json:"documents"`
}

// SimilarWords is a word of the search, in lowercase, and the words like it that the search also looked for, the
// nearest first. Two words that documents have as one, or one that they have as two, are one text with a space.
type SimilarWords struct {
	Word    string   `json:"word"`
	Similar []string `json:"similar"`
}

// SegmentMeta reports aggregate corpus metrics for an index.
type SegmentMeta struct {
	DocCount          uint32  `json:"doc_count"`
	AvgdlTitle        float32 `json:"avgdl_title"`
	AvgdlCode         float32 `json:"avgdl_code"`
	AvgdlBody         float32 `json:"avgdl_body"`
	AvgdlHeading      float32 `json:"avgdl_heading,omitempty"`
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
	// SkippedRows has, by index, how many rows of its database cannot be documents and are left out.
	SkippedRows map[string]uint64 `json:"skipped_rows,omitempty"`
	// Upgrading names indexes of an earlier version that are being built again.
	Upgrading []string `json:"upgrading,omitempty"`
	// Outdated names those that this server does not build again, as it only reads, or could not.
	Outdated []string `json:"outdated,omitempty"`
}

// WriterHealth is live writer health/staleness metadata published into state.shm.
type WriterHealth struct {
	State       string `json:"state"`
	HeartbeatMs uint64 `json:"heartbeat_ms"`
	LastSyncMs  uint64 `json:"last_sync_ms"`
	// SourceLSN is encoded as a decimal string in JSON so >2^53 cursors stay lossless across clients.
	SourceLSN uint64 `json:"source_lsn,string"`
}

// StatsResponse is returned by GET /indexes/:name/stats.
type StatsResponse struct {
	OK     bool        `json:"ok"`
	Name   string      `json:"name"`
	Schema Schema      `json:"schema"`
	Meta   SegmentMeta `json:"meta"`
	// Documents counts all that a search can find, on disk and in memory.
	Documents    int           `json:"documents"`
	L0Docs       int           `json:"l0_docs"`
	SegmentCount int           `json:"segment_count"`
	WriterHealth *WriterHealth `json:"writer_health,omitempty"`
}

// AliasResponse is returned by PUT /aliases/:name.
type AliasResponse struct {
	OK       bool    `json:"ok"`
	Alias    string  `json:"alias"`
	Index    string  `json:"index"`
	Previous *string `json:"previous"`
}

// CreateIndexOptions configures POST /indexes/:name.
type CreateIndexOptions struct {
	Schema    *Schema `json:"schema,omitempty"`
	JSONLPath string  `json:"jsonl_path,omitempty"`
	Threads   int     `json:"threads,omitempty"`
}

// MultiSearchItem represents one query inside POST /indexes/:name/msearch.
type MultiSearchItem struct {
	Q string `json:"q"`
	SearchOptions
}

// MultiIndexSearchItem represents one query targeting its own index inside POST /msearch.
type MultiIndexSearchItem struct {
	Index string `json:"index"`
	Q     string `json:"q,omitempty"`
	Query any    `json:"query,omitempty"`
	SearchOptions
}

// MarshalJSON emits "q": "" for empty text queries and omits "q" only when Query is set.
func (m MultiIndexSearchItem) MarshalJSON() ([]byte, error) {
	wire := struct {
		Index string  `json:"index"`
		Q     *string `json:"q,omitempty"`
		Query any     `json:"query,omitempty"`
		SearchOptions
	}{
		Index:         m.Index,
		Query:         m.Query,
		SearchOptions: m.SearchOptions,
	}
	if m.Query == nil || m.Q != "" {
		q := m.Q
		wire.Q = &q
	}
	return json.Marshal(wire)
}

// MultiSearchResponse is returned by MultiSearch and MSearchIndexes.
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

func (c *TalonHttpClient) ListAliases(ctx context.Context) (map[string]string, error) {
	var out struct {
		Aliases map[string]string `json:"aliases"`
	}
	if err := c.doJSON(ctx, http.MethodGet, "/aliases", nil, &out); err != nil {
		return nil, err
	}
	if out.Aliases == nil {
		out.Aliases = map[string]string{}
	}
	return out.Aliases, nil
}

func (c *TalonHttpClient) SetAlias(ctx context.Context, alias, index string) (*AliasResponse, error) {
	var out AliasResponse
	if err := c.doJSON(ctx, http.MethodPut, "/aliases/"+url.PathEscape(alias), map[string]string{"index": index}, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (c *TalonHttpClient) DeleteAlias(ctx context.Context, alias string) error {
	return c.doJSON(ctx, http.MethodDelete, "/aliases/"+url.PathEscape(alias), nil, nil)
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

// MSearchIndexes executes up to 128 independent searches across different indexes in one HTTP round-trip.
// Each item specifies its own Index alongside normal search fields (Q or Query, SearchOptions).
func (c *TalonHttpClient) MSearchIndexes(ctx context.Context, requests []MultiIndexSearchItem) (*MultiSearchResponse, error) {
	if requests == nil {
		requests = []MultiIndexSearchItem{}
	}
	payload := struct {
		Requests []MultiIndexSearchItem `json:"requests"`
	}{Requests: requests}
	var out MultiSearchResponse
	if err := c.doJSON(ctx, http.MethodPost, "/msearch", payload, &out); err != nil {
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
func checkSyncFilter(filter Filter) error {
	if len(filter) == 0 {
		return errors.New("sync filter is empty; pass nil to cover the whole index")
	}
	return nil
}

// BeginSync starts a sync. filter, when set, limits which documents may be deleted.
func (c *TalonHttpClient) BeginSync(ctx context.Context, index string, filter Filter) (*SyncSession, error) {
	var out struct {
		SyncID string `json:"sync_id"`
		Index  string `json:"index"`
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
		switch dst := out.(type) {
		case *SearchResponse:
			var page searchPage
			if json.Unmarshal(body, &page) == nil {
				*dst = *page.result()
				return nil
			}
		case *MultiSearchResponse:
			var pages struct {
				Results []searchPage `json:"results"`
			}
			if json.Unmarshal(body, &pages) == nil {
				if pages.Results != nil {
					dst.Results = make([]SearchResponse, len(pages.Results))
					for i := range pages.Results {
						dst.Results[i] = *pages.Results[i].result()
					}
				}
				return nil
			}
		}
		// For malformed replies, keep the error of the public response type.
		return json.Unmarshal(body, out)
	}
	return err
}

// send returns the body of a good answer and its type.
func (c *TalonHttpClient) send(ctx context.Context, method, route string, reqBody any, accept string) ([]byte, string, error) {
	body, hdr, err := c.sendWithHeaders(ctx, method, route, reqBody, accept)
	if err != nil {
		return nil, "", err
	}
	return body, hdr.Get("Content-Type"), nil
}

func (c *TalonHttpClient) sendWithHeaders(ctx context.Context, method, route string, reqBody any, accept string) ([]byte, http.Header, error) {
	var reader io.Reader
	if reqBody != nil {
		raw, err := json.Marshal(reqBody)
		if err != nil {
			return nil, nil, err
		}
		reader = bytes.NewReader(raw)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.baseURL+route, reader)
	if err != nil {
		return nil, nil, err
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
		return nil, nil, err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		return nil, nil, err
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
		return nil, nil, &TalonHttpError{Status: resp.StatusCode, Code: code, Body: string(body), Msg: msg}
	}
	return body, resp.Header, nil
}
