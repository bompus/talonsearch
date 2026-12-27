package talonsearch

import (
	"context"
	"maps"
	"net/http"
)

// severalSearch asks for a search of several indexes. Op is only for the native library.
type severalSearch struct {
	Op      string   `json:"op,omitempty"`
	Indexes []string `json:"indexes"`
	Q       string   `json:"q"`
	SearchOptions
}

func newSeveralSearch(indexes []string, query string, opts *SearchOptions) severalSearch {
	req := severalSearch{Indexes: indexes, Q: query}
	if opts != nil {
		req.SearchOptions = *opts
	}
	return req
}

func severalStructured(indexes []string, request map[string]any) map[string]any {
	req := maps.Clone(request)
	if req == nil {
		req = map[string]any{}
	}
	req["indexes"] = indexes
	return req
}

type severalCompletion struct {
	Indexes []string `json:"indexes"`
	completeRequest
}

// SearchIndexes searches several indexes as if they were one, for example one for each year. Each hit
// names its Index. A filter holds in all of them.
func (c *TalonHttpClient) SearchIndexes(ctx context.Context, indexes []string, query string, opts *SearchOptions) (*SearchResponse, error) {
	return c.searchSeveral(ctx, newSeveralSearch(indexes, query, opts))
}

// SearchIndexesStructured is SearchIndexes for a structured `SearchRequest`, as in SearchStructured.
func (c *TalonHttpClient) SearchIndexesStructured(ctx context.Context, indexes []string, request map[string]any) (*SearchResponse, error) {
	return c.searchSeveral(ctx, severalStructured(indexes, request))
}

func (c *TalonHttpClient) searchSeveral(ctx context.Context, request any) (*SearchResponse, error) {
	var out SearchResponse
	if err := c.doJSON(ctx, http.MethodPost, "/search", request, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// CompleteIndexes completes the last word of a search from several indexes. See Complete.
func (c *TalonHttpClient) CompleteIndexes(ctx context.Context, indexes []string, query string, opts *CompleteOptions) ([]string, error) {
	var out struct {
		Completions []string `json:"completions"`
	}
	req := severalCompletion{indexes, newCompleteRequest("", query, opts)}
	err := c.doJSON(ctx, http.MethodPost, "/complete", req, &out)
	return out.Completions, err
}

// NamedIndex is an open index in a search of several, and the name that its hits get.
type NamedIndex struct {
	Name  string
	Index *TalonNativeIndex
}
