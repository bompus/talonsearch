package talonsearch

import (
	"encoding/json"
	"os"
	"reflect"
	"slices"
	"strings"
	"testing"
)

type severalCase struct {
	Indexes     []string        `json:"indexes"`
	Q           string          `json:"q"`
	Query       map[string]any  `json:"query"`
	Options     json.RawMessage `json:"options"`
	Hits        [][2]any        `json:"hits"`
	Total       *int            `json:"total"`
	Title       string          `json:"title"`
	Corrected   []Correction    `json:"corrected"`
	Completions []string        `json:"completions"`
	Error       string          `json:"error"`
}

type severalTable struct {
	Indexes map[string]struct {
		Schema Schema           `json:"schema"`
		Docs   []map[string]any `json:"docs"`
	} `json:"indexes"`
	Searches    []severalCase `json:"searches"`
	Completions []severalCase `json:"completions"`
}

func readSeveralTable(t *testing.T) *severalTable {
	t.Helper()
	raw, err := os.ReadFile("../../conformance/several-indexes.json")
	if err != nil {
		t.Fatal(err)
	}
	var table severalTable
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	return &table
}

type severalCalls struct {
	search     func(indexes []string, query string, opts *SearchOptions) (*SearchResponse, error)
	structured func(indexes []string, request map[string]any) (*SearchResponse, error)
	complete   func(indexes []string, query string, opts *CompleteOptions) ([]string, error)
}

// exerciseSeveral runs the table of tests that all clients share.
func exerciseSeveral(t *testing.T, table *severalTable, calls severalCalls, isHTTP bool) {
	t.Helper()
	for i, c := range slices.Concat(table.Searches, table.Completions) {
		if !isHTTP && slices.Contains(c.Indexes, "gone") {
			continue
		}
		var opts SearchOptions
		var own struct {
			Filter map[string]any `json:"filter"`
		}
		if c.Options != nil {
			if err := json.Unmarshal(c.Options, &opts); err != nil {
				t.Fatal(err)
			}
			if err := json.Unmarshal(c.Options, &own); err != nil {
				t.Fatal(err)
			}
		}
		if own.Filter != nil {
			opts.Filter = &FilterSpec{Fields: own.Filter}
		}
		var found *SearchResponse
		var completions []string
		var err error
		switch {
		case i >= len(table.Searches):
			completions, err = calls.complete(c.Indexes, c.Q, &CompleteOptions{Filter: opts.Filter})
		case c.Query != nil:
			request := map[string]any{}
			if c.Options != nil {
				if err := json.Unmarshal(c.Options, &request); err != nil {
					t.Fatal(err)
				}
			}
			request["query"] = c.Query
			found, err = calls.structured(c.Indexes, request)
		default:
			found, err = calls.search(c.Indexes, c.Q, &opts)
		}
		if c.Error != "" {
			if err == nil || !strings.Contains(err.Error(), c.Error) {
				t.Fatalf("http %v, %+v: %v", isHTTP, c, err)
			}
			continue
		}
		if err != nil {
			t.Fatalf("http %v, %+v: %v", isHTTP, c, err)
		}
		if found == nil {
			if !slices.Equal(completions, c.Completions) {
				t.Fatalf("http %v, %+v: %v", isHTTP, c, completions)
			}
			continue
		}
		hits := [][2]any{}
		for _, h := range found.Hits {
			hits = append(hits, [2]any{h.Index, float64(h.ID)})
		}
		total := len(hits)
		if c.Total != nil {
			total = *c.Total
		}
		if !reflect.DeepEqual(hits, c.Hits) || int(found.TotalHits) != total ||
			!reflect.DeepEqual(found.Corrected, c.Corrected) || found.Hits[0].HighlightedTitle != c.Title {
			t.Fatalf("http %v, %+v: %+v", isHTTP, c, found)
		}
	}
}
