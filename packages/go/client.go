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
	"strconv"
	"strings"
	"time"
)

// HTTPError is returned when talonsearchd replies with a non-2xx HTTP status.
type HTTPError struct {
	Status int
	Code   string
	Body   string
	Msg    string
}

func (e *HTTPError) Error() string {
	return fmt.Sprintf("TalonSearch HTTP %d (%s): %s", e.Status, e.Code, e.Msg)
}

// Doc represents a TalonSearch document (8-field fixed schema).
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

// Schema configures stemming, infix n-grams, field weights, and query-time synonyms.
type Schema struct {
	Stemmer           string     `json:"stemmer,omitempty"`
	MinInfixLen       *uint8     `json:"min_infix_len,omitempty"`
	WeightTitle       float32    `json:"weight_title,omitempty"`
	WeightCode        float32    `json:"weight_code,omitempty"`
	WeightBody        float32    `json:"weight_body,omitempty"`
	DocstoreBlockSize uint16     `json:"docstore_block_size,omitempty"`
	Synonyms          [][]string `json:"synonyms,omitempty"`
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
	return json.Marshal(w)
}

// SearchOptions controls query ranking, filtering, pagination, snippets, and hydration.
type SearchOptions struct {
	Limit                int           `json:"limit,omitempty"`
	Offset               int           `json:"offset,omitempty"`
	Filter               *FilterSpec   `json:"filter,omitempty"`
	ExcludeTerms         []string      `json:"exclude_terms,omitempty"`
	FieldWeights         *FieldWeights `json:"field_weights,omitempty"`
	SortBy               string        `json:"sort_by,omitempty"`
	NeedExactTotal       bool          `json:"need_exact_total,omitempty"`
	NeedFacets           bool          `json:"need_facets,omitempty"`
	EnableProximityBoost *bool         `json:"enable_proximity_boost,omitempty"`
	HighlightBody        bool          `json:"highlight_body,omitempty"`
	IncludeDocs          bool          `json:"include_docs,omitempty"`
	HighlightPre         string        `json:"highlight_pre,omitempty"`
	HighlightPost        string        `json:"highlight_post,omitempty"`
	SnippetChars         int           `json:"snippet_chars,omitempty"`
	Explain              bool          `json:"explain,omitempty"`
}

// SearchHit is one ranked result returned by Search or MultiSearch.
type SearchHit struct {
	ID          uint64          `json:"id"`
	Score       float32         `json:"score"`
	Snippet     string          `json:"snippet,omitempty"`
	Doc         *Doc            `json:"doc,omitempty"`
	Explanation json.RawMessage `json:"explanation,omitempty"`
}

// SearchResponse is returned by Search and MultiSearch items.
type SearchResponse struct {
	Hits      []SearchHit     `json:"hits"`
	TotalHits uint64          `json:"total_hits"`
	Facets    json.RawMessage `json:"facets,omitempty"`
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
}

// StatsResponse is returned by GET /indexes/:name/stats.
type StatsResponse struct {
	OK           bool        `json:"ok"`
	Name         string      `json:"name"`
	Schema       Schema      `json:"schema"`
	Meta         SegmentMeta `json:"meta"`
	L0Docs       int         `json:"l0_docs"`
	SegmentCount int         `json:"segment_count"`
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

// Client is a concurrency-safe, keep-alive HTTP/1.1 client for talonsearchd.
type Client struct {
	baseURL string
	http    *http.Client
	headers http.Header
}

// NewClient creates a Client targeting baseURL (e.g. "http://127.0.0.1:7700").
// When WithUnixSocket is set, baseURL defaults to "http://localhost" if empty.
func NewClient(baseURL string, opts ...ClientOption) *Client {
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
	return &Client{
		baseURL: strings.TrimRight(baseURL, "/"),
		http:    hc,
		headers: cfg.headers,
	}
}

// Close closes idle keep-alive connections held by the client transport.
func (c *Client) Close() {
	c.http.CloseIdleConnections()
}

func (c *Client) Health(ctx context.Context) (*HealthResponse, error) {
	var out HealthResponse
	if err := c.doJSON(ctx, http.MethodGet, "/health", nil, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (c *Client) ListIndexes(ctx context.Context) ([]string, error) {
	var out []string
	if err := c.doJSON(ctx, http.MethodGet, "/indexes", nil, &out); err != nil {
		return nil, err
	}
	return out, nil
}

func (c *Client) CreateIndex(ctx context.Context, name string, opts *CreateIndexOptions) (*SegmentMeta, error) {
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

func (c *Client) DeleteIndex(ctx context.Context, name string) error {
	return c.doJSON(ctx, http.MethodDelete, "/indexes/"+url.PathEscape(name), nil, nil)
}

func (c *Client) Stats(ctx context.Context, name string) (*StatsResponse, error) {
	var out StatsResponse
	if err := c.doJSON(ctx, http.MethodGet, "/indexes/"+url.PathEscape(name)+"/stats", nil, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (c *Client) Search(ctx context.Context, index, query string, opts *SearchOptions) (*SearchResponse, error) {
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
func (c *Client) SearchStructured(ctx context.Context, index string, request map[string]any) (*SearchResponse, error) {
	var out SearchResponse
	if err := c.doJSON(ctx, http.MethodPost, "/indexes/"+url.PathEscape(index)+"/search", request, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (c *Client) MultiSearch(ctx context.Context, index string, items []MultiSearchItem) (*MultiSearchResponse, error) {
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

func (c *Client) Upsert(ctx context.Context, index string, docs []Doc) (int, error) {
	if docs == nil {
		docs = []Doc{}
	}
	var out struct {
		OK    bool `json:"ok"`
		Count int  `json:"count"`
	}
	if err := c.doJSON(ctx, http.MethodPost, "/indexes/"+url.PathEscape(index)+"/documents", docs, &out); err != nil {
		return 0, err
	}
	return out.Count, nil
}

func (c *Client) IngestSegment(ctx context.Context, index string, docs []Doc, threads int) (int, error) {
	if docs == nil {
		docs = []Doc{}
	}
	route := "/indexes/" + url.PathEscape(index) + "/documents?mode=segment"
	if threads > 0 {
		route += "&threads=" + strconv.Itoa(threads)
	}
	var out struct {
		OK    bool `json:"ok"`
		Count int  `json:"count"`
	}
	if err := c.doJSON(ctx, http.MethodPost, route, docs, &out); err != nil {
		return 0, err
	}
	return out.Count, nil
}

// GetDoc returns (nil, nil) when the document does not exist or has been deleted.
func (c *Client) GetDoc(ctx context.Context, index string, id uint64) (*Doc, error) {
	var out Doc
	err := c.doJSON(ctx, http.MethodGet, "/indexes/"+url.PathEscape(index)+"/documents/"+strconv.FormatUint(id, 10), nil, &out)
	if err != nil {
		var he *HTTPError
		if errors.As(err, &he) && he.Status == http.StatusNotFound && he.Code == "document_not_found" {
			return nil, nil
		}
		return nil, err
	}
	return &out, nil
}

func (c *Client) GetDocs(ctx context.Context, index string, ids []uint64) ([]*Doc, error) {
	if ids == nil {
		ids = []uint64{}
	}
	payload := struct {
		IDs []uint64 `json:"ids"`
	}{IDs: ids}
	var out struct {
		OK   bool   `json:"ok"`
		Docs []*Doc `json:"docs"`
	}
	if err := c.doJSON(ctx, http.MethodPost, "/indexes/"+url.PathEscape(index)+"/documents/get", payload, &out); err != nil {
		return nil, err
	}
	return out.Docs, nil
}

func (c *Client) Delete(ctx context.Context, index string, id uint64) error {
	return c.doJSON(ctx, http.MethodDelete, "/indexes/"+url.PathEscape(index)+"/documents/"+strconv.FormatUint(id, 10), nil, nil)
}

func (c *Client) DeleteBatch(ctx context.Context, index string, ids []uint64) (int, error) {
	if ids == nil {
		ids = []uint64{}
	}
	payload := struct {
		IDs []uint64 `json:"ids"`
	}{IDs: ids}
	var out struct {
		OK    bool `json:"ok"`
		Count int  `json:"count"`
	}
	if err := c.doJSON(ctx, http.MethodDelete, "/indexes/"+url.PathEscape(index)+"/documents", payload, &out); err != nil {
		return 0, err
	}
	return out.Count, nil
}

func (c *Client) Flush(ctx context.Context, index string, threads int) (*SegmentMeta, error) {
	var body any = struct{}{}
	if threads > 0 {
		body = struct {
			Threads int `json:"threads"`
		}{Threads: threads}
	}
	var out struct {
		OK   bool        `json:"ok"`
		Meta SegmentMeta `json:"meta"`
	}
	if err := c.doJSON(ctx, http.MethodPost, "/indexes/"+url.PathEscape(index)+"/flush", body, &out); err != nil {
		return nil, err
	}
	return &out.Meta, nil
}

func (c *Client) Compact(ctx context.Context, index string, threads int) (*SegmentMeta, error) {
	var body any = struct{}{}
	if threads > 0 {
		body = struct {
			Threads int `json:"threads"`
		}{Threads: threads}
	}
	var out struct {
		OK   bool        `json:"ok"`
		Meta SegmentMeta `json:"meta"`
	}
	if err := c.doJSON(ctx, http.MethodPost, "/indexes/"+url.PathEscape(index)+"/compact", body, &out); err != nil {
		return nil, err
	}
	return &out.Meta, nil
}

func (c *Client) doJSON(ctx context.Context, method, route string, reqBody, out any) error {
	var reader io.Reader
	if reqBody != nil {
		raw, err := json.Marshal(reqBody)
		if err != nil {
			return err
		}
		reader = bytes.NewReader(raw)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.baseURL+route, reader)
	if err != nil {
		return err
	}
	req.Header.Set("Accept", "application/json")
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
		return err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		return err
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
		return &HTTPError{Status: resp.StatusCode, Code: code, Body: string(body), Msg: msg}
	}
	if out != nil && len(body) > 0 {
		return json.Unmarshal(body, out)
	}
	return nil
}
