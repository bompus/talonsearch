package talonsearch

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/http/httputil"
	neturl "net/url"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestClientTCPAndUnixSocket(t *testing.T) {
	repoRoot, err := filepath.Abs(filepath.Join("..", ".."))
	if err != nil {
		t.Fatal(err)
	}
	daemonName := "talonsearchd"
	if runtime.GOOS == "windows" {
		daemonName += ".exe"
	}
	daemonBin := filepath.Join(repoRoot, "target", "release", daemonName)
	if _, err := os.Stat(daemonBin); err != nil {
		t.Fatalf("missing %s (run `bun run build:native` first): %v", daemonBin, err)
	}

	tmpDir := t.TempDir()
	dataDir := filepath.Join(tmpDir, "data")
	args := []string{"--data-dir", dataDir, "--http", "127.0.0.1:0"}
	var unixSock string
	if runtime.GOOS != "windows" {
		unixSock = filepath.Join(tmpDir, "http.sock")
		args = append(args, "--http-unix", unixSock)
	}

	cmd := exec.Command(daemonBin, args...)
	stderr, err := cmd.StderrPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = cmd.Process.Kill()
		_ = cmd.Wait()
	}()

	// The server says which port it got.
	urlCh := make(chan string, 1)
	go func() {
		listening := regexp.MustCompile(`listening on (http://127\.0\.0\.1:\d+)`)
		sc := bufio.NewScanner(stderr)
		for sc.Scan() {
			if found := listening.FindStringSubmatch(sc.Text()); found != nil {
				urlCh <- found[1]
			}
		}
		close(urlCh)
	}()
	var url string
	select {
	case url = <-urlCh:
		if url == "" {
			t.Fatal("talonsearchd exited before it listened")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("talonsearchd startup timeout")
	}

	ctx := context.Background()
	tcp := NewTalonHttpClient(url)
	defer tcp.Close()
	uds := tcp
	if unixSock != "" {
		uds = NewTalonHttpClient("", WithUnixSocket(unixSock))
		defer uds.Close()
	}

	health, err := tcp.Health(ctx)
	if err != nil || !health.OK {
		t.Fatalf("Health failed: %v %+v", err, health)
	}

	if _, err := tcp.CreateIndex(ctx, "articles", &CreateIndexOptions{
		Schema: &Schema{
			Fields:          articleFields,
			Language:        "english",
			Synonyms:        [][]string{{"writeup", "disciplinary"}},
			TypedWordsFirst: true,
		},
	}); err != nil {
		t.Fatalf("CreateIndex failed: %v", err)
	}

	indexes, err := tcp.ListIndexes(ctx)
	if err != nil || len(indexes) != 1 || indexes[0] != "articles" {
		t.Fatalf("ListIndexes got %v, err=%v", indexes, err)
	}

	n, err := tcp.Upsert(ctx, "articles", []article{
		{ID: 1, TenantID: 7, Category: "law", Status: "active", Year: 2026, Code: "LAW-001", Title: "Paid Family Leave", Body: "Registered nurses qualify for paid family leave."},
		{ID: 2, TenantID: 7, Category: "form", Status: "active", Year: 2025, Code: "MCQUEEN-02", Title: "Disciplinary Warning Form", Body: "Formal coaching and disciplinary documentation."},
	})
	if err != nil || n != 2 {
		t.Fatalf("Upsert got n=%d err=%v", n, err)
	}

	res, err := uds.Search(ctx, "articles", "writeup", &SearchOptions{
		Filter:      Filter{"tenant_id": 7, "status": "active"},
		Highlight:   true,
		IncludeDocs: true,
	})
	if err != nil || len(res.Hits) != 1 || res.Hits[0].ID != 2 || !strings.Contains(string(res.Hits[0].RawDoc), "MCQUEEN-02") {
		t.Fatalf("UDS Search unexpected: %+v err=%v", res, err)
	}

	// Fail-closed ACL: an empty slice of customers must stay [] and return 0 hits.
	emptyRes, err := uds.Search(ctx, "articles", "family", &SearchOptions{
		Filter: Filter{"tenant_id": []uint32{}},
	})
	if err != nil || len(emptyRes.Hits) != 0 || emptyRes.TotalHits != 0 {
		t.Fatalf("empty slice must fail closed with 0 hits, got %+v err=%v", emptyRes, err)
	}

	// A customer can be nil by mistake, which must not mean every tenant.
	_, err = uds.Search(ctx, "articles", "family", &SearchOptions{Filter: Filter{"tenant_id": nil}})
	if err == nil || !strings.Contains(err.Error(), "filter `tenant_id` has no value") {
		t.Fatalf("a nil customer must be refused, got %v", err)
	}

	ms, err := uds.MultiSearch(ctx, "articles", []MultiSearchItem{
		{Q: "family", SearchOptions: SearchOptions{IncludeDocs: true}},
		{Q: "", SearchOptions: SearchOptions{Filter: Filter{"tenant_id": 7, "category": "law"}}},
		{Q: "overtime", SearchOptions: SearchOptions{Limit: 5}},
	})
	if err != nil || len(ms.Results) != 3 || len(ms.Results[0].Hits) != 1 || ms.Results[0].Hits[0].Doc == nil || len(ms.Results[1].Hits) != 1 || ms.Results[1].Hits[0].ID != 1 {
		t.Fatalf("MultiSearch unexpected: %+v err=%v", ms, err)
	}

	own := NewTalonHttpClient(tcp.baseURL, WithHeader("Accept", "application/json"))
	if found, err := own.SearchIDs(ctx, "articles", "family", nil); err != nil || fmt.Sprint(found.IDs) != "[1]" {
		t.Fatalf("SearchIDs with an Accept header of its own: %+v err=%v", found, err)
	}
	found, err := uds.SearchIDs(ctx, "articles", "family | disciplinary", nil)
	if err != nil || fmt.Sprint(found.IDs) != "[1 2]" || found.TotalHits != 2 {
		t.Fatalf("SearchIDs unexpected: %+v err=%v", found, err)
	}

	var doc1 article
	if _, err := tcp.GetInto(ctx, "articles", 1, &doc1); err != nil || doc1.Code != "LAW-001" {
		t.Fatalf("GetDoc(1) got %+v err=%v", doc1, err)
	}
	miss, err := tcp.GetDoc(ctx, "articles", 999999)
	if err != nil || miss != nil {
		t.Fatalf("GetDoc(999999) expected (nil, nil), got (%+v, %v)", miss, err)
	}
	batchDocs, err := tcp.GetDocs(ctx, "articles", []uint64{1, 2, 999999})
	if err != nil || len(batchDocs) != 3 || batchDocs[0] == nil || batchDocs[1] == nil || batchDocs[2] != nil {
		t.Fatalf("GetDocs unexpected: %+v err=%v", batchDocs, err)
	}

	// More IDs than one call takes, and two documents that are too large for one answer.
	if _, err := tcp.CreateIndex(ctx, "large", nil); err != nil {
		t.Fatal(err)
	}
	body := strings.Repeat("large ", 1_500_000)
	if _, err := tcp.Upsert(ctx, "large", []Doc{{ID: 1, Body: body}, {ID: 2, Body: body}}); err != nil {
		t.Fatal(err)
	}
	many := []uint64{1}
	for range [1500]int{} {
		many = append(many, 7)
	}
	many = append(many, 2, 1)
	large, err := tcp.GetDocs(ctx, "large", many)
	if err != nil || len(large) != len(many) {
		t.Fatalf("GetDocs of many: %d documents, err=%v", len(large), err)
	}
	for i, d := range large {
		if (d == nil) != (many[i] == 7) || d != nil && d.ID != many[i] {
			t.Fatalf("GetDocs of many: %d at %d", many[i], i)
		}
	}
	if none, err := tcp.GetDocs(ctx, "large", nil); err != nil || len(none) != 0 {
		t.Fatalf("GetDocs of none: %v err=%v", none, err)
	}
	_, err = tcp.Search(ctx, "large", strings.Repeat("a", 5<<20), nil)
	var refused *TalonHttpError
	if !errors.As(err, &refused) || refused.Status != 413 || !strings.Contains(err.Error(), "4 MiB at most") {
		t.Fatalf("a search of 5 MiB: %v", err)
	}
	if err := tcp.DeleteIndex(ctx, "large"); err != nil {
		t.Fatal(err)
	}

	if _, err := tcp.Upsert(ctx, "articles", []article{
		{ID: 3, TenantID: 7, Category: "policy", Status: "active", Year: 2026, Code: "POL-03", Title: "Travel Policy", Body: "Book early."},
	}); err != nil {
		t.Fatalf("Upsert failed: %v", err)
	}
	if _, err := tcp.CreateIndex(ctx, "products", &CreateIndexOptions{Schema: productSchema}); err != nil {
		t.Fatal(err)
	}
	exerciseMapped(t, mappedIndex{
		upsert:     func(d any) (int, error) { return tcp.Upsert(ctx, "products", d) },
		update:     func(id, c any) (bool, error) { return tcp.Update(ctx, "products", id, c) },
		updateMany: func(d any) (*UpdateReport, error) { return tcp.UpdateMany(ctx, "products", d) },
		sync: func(d any, o *SyncOptions) (*SyncReport, error) {
			return tcp.Sync(ctx, "products", d, o)
		},
		getInto: func(id, out any) (bool, error) { return tcp.GetInto(ctx, "products", id, out) },
		search: func(q string, o *SearchOptions) (*SearchResponse, error) {
			return tcp.Search(ctx, "products", q, o)
		},
		complete: func(q string, o *CompleteOptions) ([]string, error) {
			return tcp.Complete(ctx, "products", q, o)
		},
		searchIDs: func(q string, o *IDsOptions) (*MatchingIDs, error) {
			return tcp.SearchIDs(ctx, "products", q, o)
		},
		delete: func(ids ...any) error { return tcp.Delete(ctx, "products", ids...) },
	})
	several := readSeveralTable(t)
	for name, index := range several.Indexes {
		if _, err := tcp.CreateIndex(ctx, name, &CreateIndexOptions{Schema: &index.Schema}); err != nil {
			t.Fatal(err)
		}
		if _, err := tcp.Upsert(ctx, name, index.Docs); err != nil {
			t.Fatal(err)
		}
	}
	for _, c := range []*TalonHttpClient{tcp, uds} {
		exerciseSeveral(t, several, severalCalls{
			search: func(indexes []string, q string, o *SearchOptions) (*SearchResponse, error) {
				return c.SearchIndexes(ctx, indexes, q, o)
			},
			structured: func(indexes []string, r map[string]any) (*SearchResponse, error) {
				return c.SearchIndexesStructured(ctx, indexes, r)
			},
			complete: func(indexes []string, q string, o *CompleteOptions) ([]string, error) {
				return c.CompleteIndexes(ctx, indexes, q, o)
			},
		}, true)

		het, err := c.MSearchIndexes(ctx, []MultiIndexSearchItem{
			{Index: "articles", Q: "family", SearchOptions: SearchOptions{IncludeDocs: true}},
			{Index: "articles", Q: "", SearchOptions: SearchOptions{Filter: Filter{"tenant_id": 7, "category": "law"}}},
			{Index: "products", Q: "mug", SearchOptions: SearchOptions{Filter: Filter{"account_id": 7}, IncludeDocs: true}},
			{Index: "products", Query: map[string]any{"kind": "match_all"}, SearchOptions: SearchOptions{Limit: 1}},
		})
		if err != nil || len(het.Results) != 4 || len(het.Results[0].Hits) != 1 || het.Results[0].Hits[0].ID != 1 || len(het.Results[1].Hits) != 1 || het.Results[1].Hits[0].ID != 1 || len(het.Results[2].Hits) != 1 || het.Results[2].Hits[0].Key != "0198c7a2/7e5b+7c31" || len(het.Results[3].Hits) != 1 {
			t.Fatalf("MSearchIndexes unexpected: %+v err=%v", het, err)
		}
	}
	_, err = tcp.MSearchIndexes(ctx, []MultiIndexSearchItem{{Index: "missing_idx", Q: "family"}})
	var missingErr *TalonHttpError
	if !errors.As(err, &missingErr) || missingErr.Status != http.StatusNotFound || missingErr.Code != "index_not_found" {
		t.Fatalf("MSearchIndexes unknown index expected 404 index_not_found, got %v", err)
	}
	if err := tcp.Delete(ctx, "articles", 2, 3); err != nil {
		t.Fatalf("Delete failed: %v", err)
	}
	if err := tcp.Persist(ctx, "articles"); err != nil {
		t.Fatalf("Persist failed: %v", err)
	}
	if _, err := tcp.Compact(ctx, "articles", 1); err != nil {
		t.Fatalf("Compact failed: %v", err)
	}
	stats, err := tcp.Stats(ctx, "articles")
	if err != nil || stats.Meta.DocCount != 1 || stats.Documents != 1 {
		t.Fatalf("Stats unexpected: %+v err=%v", stats, err)
	}

	// Duplicate index returns typed 409 TalonHttpError
	_, err = tcp.CreateIndex(ctx, "articles", nil)
	var he *TalonHttpError
	if !errors.As(err, &he) || he.Status != http.StatusConflict {
		t.Fatalf("expected 409 TalonHttpError, got %v", err)
	}

	// Atomic index aliases
	aliases, err := tcp.ListAliases(ctx)
	if err != nil || len(aliases) != 0 {
		t.Fatalf("ListAliases expected empty, got %v err=%v", aliases, err)
	}
	if _, err := tcp.CreateIndex(ctx, "articles_v2", nil); err != nil {
		t.Fatalf("CreateIndex articles_v2 failed: %v", err)
	}
	if _, err := tcp.Upsert(ctx, "articles_v2", Doc{ID: 99, Title: "Solar Lantern"}); err != nil {
		t.Fatalf("Upsert articles_v2 failed: %v", err)
	}
	created, err := tcp.SetAlias(ctx, "live", "articles")
	if err != nil || !created.OK || created.Alias != "live" || created.Index != "articles" || created.Previous != nil {
		t.Fatalf("SetAlias create unexpected: %+v err=%v", created, err)
	}
	aliases, err = uds.ListAliases(ctx)
	if err != nil || aliases["live"] != "articles" || len(aliases) != 1 {
		t.Fatalf("ListAliases unexpected: %v err=%v", aliases, err)
	}
	if aliasRes, err := uds.Search(ctx, "live", "family", nil); err != nil || len(aliasRes.Hits) != 1 || aliasRes.Hits[0].ID != 1 {
		t.Fatalf("Search via alias v1 unexpected: %+v err=%v", aliasRes, err)
	}
	err = tcp.DeleteIndex(ctx, "articles")
	if !errors.As(err, &he) || he.Status != http.StatusConflict || he.Code != "index_has_aliases" {
		t.Fatalf("DeleteIndex while aliased expected 409 index_has_aliases, got %v", err)
	}
	err = tcp.DeleteIndex(ctx, "live")
	if !errors.As(err, &he) || he.Status != http.StatusConflict || he.Code != "is_alias" {
		t.Fatalf("DeleteIndex on alias expected 409 is_alias, got %v", err)
	}
	swapped, err := tcp.SetAlias(ctx, "live", "articles_v2")
	if err != nil || !swapped.OK || swapped.Index != "articles_v2" || swapped.Previous == nil || *swapped.Previous != "articles" {
		t.Fatalf("SetAlias swap unexpected: %+v err=%v", swapped, err)
	}
	if aliasRes, err := uds.Search(ctx, "live", "lantern", nil); err != nil || len(aliasRes.Hits) != 1 || aliasRes.Hits[0].ID != 99 {
		t.Fatalf("Search via alias v2 unexpected: %+v err=%v", aliasRes, err)
	}
	// Sync started via alias stays exclusively on `/indexes/<alias>/...` (alias-scoped reverse
	// proxy) while remaining pinned to the originating physical index across a mid-sync swap.
	upstream, err := neturl.Parse(url)
	if err != nil {
		t.Fatalf("parse url: %v", err)
	}
	rp := httputil.NewSingleHostReverseProxy(upstream)
	var proxyMu sync.Mutex
	var proxyPaths []string
	proxySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		proxyMu.Lock()
		proxyPaths = append(proxyPaths, r.Method+" "+r.URL.Path)
		proxyMu.Unlock()
		if !strings.HasPrefix(r.URL.Path, "/indexes/live/sync") {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusForbidden)
			_, _ = w.Write([]byte(`{"ok":false,"code":"forbidden","error":"alias-only proxy"}`))
			return
		}
		rp.ServeHTTP(w, r)
	}))
	defer proxySrv.Close()
	proxied := NewTalonHttpClient(proxySrv.URL)
	defer proxied.Close()

	sess, err := proxied.BeginSync(ctx, "live", nil)
	if err != nil {
		t.Fatalf("BeginSync via alias failed: %v", err)
	}
	if err := sess.Put(ctx, []Doc{{ID: 99, Title: "Solar Lantern"}}); err != nil {
		t.Fatalf("Sync Put 1 failed: %v", err)
	}
	if _, err := tcp.SetAlias(ctx, "live", "articles"); err != nil {
		t.Fatalf("SetAlias mid-sync failed: %v", err)
	}
	if err := sess.Put(ctx, []Doc{{ID: 100, Title: "Camp Stove"}}); err != nil {
		t.Fatalf("Sync Put 2 after alias swap failed: %v", err)
	}
	if rep, err := sess.Commit(ctx, false); err != nil || rep.Written != 1 || rep.Unchanged != 1 || rep.Deleted != 0 {
		t.Fatalf("Sync Commit after alias swap unexpected: %+v err=%v", rep, err)
	}
	proxyMu.Lock()
	gotPaths := append([]string(nil), proxyPaths...)
	proxyMu.Unlock()
	if len(gotPaths) != 4 {
		t.Fatalf("expected 4 alias-scoped sync requests, got %v", gotPaths)
	}
	for _, entry := range gotPaths {
		if !strings.HasPrefix(entry, "POST /indexes/live/sync") {
			t.Fatalf("expected alias-only sync route, got %q", entry)
		}
	}
	if doc100, err := tcp.GetDoc(ctx, "articles", 100); err != nil || doc100 != nil {
		t.Fatalf("expected articles untouched by v2 sync, got %+v err=%v", doc100, err)
	}
	if err := tcp.DeleteAlias(ctx, "live"); err != nil {
		t.Fatalf("DeleteAlias failed: %v", err)
	}
	if aliases, err := tcp.ListAliases(ctx); err != nil || len(aliases) != 0 {
		t.Fatalf("ListAliases after delete expected empty, got %v err=%v", aliases, err)
	}
	if err := tcp.DeleteIndex(ctx, "articles_v2"); err != nil {
		t.Fatalf("DeleteIndex articles_v2 failed: %v", err)
	}

	if err := tcp.DeleteIndex(ctx, "articles"); err != nil {
		t.Fatalf("DeleteIndex failed: %v", err)
	}
}

type product struct {
	UUID    string  `json:"uuid"`
	Name    string  `json:"name"`
	Summary string  `json:"summary,omitempty"`
	Details string  `json:"details,omitempty"`
	Account uint32  `json:"account_id,omitempty"`
	State   string  `json:"state,omitempty"`
	Price   float64 `json:"price,omitempty"`
}

var productSchema = &Schema{Fields: Fields{
	{Name: "uuid", Is: "text_id"}, {Name: "name", Is: "title"}, {Name: "summary", Is: "text"},
	{Name: "details", Is: "text"}, {Name: "account_id", Is: "customer"}, {Name: "state", Is: "filter"},
	{Name: "price", Is: "number"},
}}

type article struct {
	ID       uint64 `json:"id"`
	TenantID uint32 `json:"tenant_id"`
	Category string `json:"category"`
	Status   string `json:"status"`
	Year     int    `json:"year"`
	Code     string `json:"code"`
	Title    string `json:"title"`
	Body     string `json:"body"`
}

var articleFields = Fields{
	{Name: "tenant_id", Is: "customer"}, {Name: "category", Is: "filter"}, {Name: "status", Is: "filter"},
	{Name: "year", Is: "number"}, {Name: "code", Is: "code"}, {Name: "title", Is: "title"}, {Name: "body", Is: "text"},
}

// mappedIndex is the call shape shared by both clients, so they run the same assertions.
type mappedIndex struct {
	upsert     func(docs any) (int, error)
	update     func(id, changes any) (bool, error)
	updateMany func(docs any) (*UpdateReport, error)
	sync       func(docs any, opts *SyncOptions) (*SyncReport, error)
	getInto    func(id, out any) (bool, error)
	search     func(q string, opts *SearchOptions) (*SearchResponse, error)
	complete   func(q string, opts *CompleteOptions) ([]string, error)
	searchIDs  func(q string, opts *IDsOptions) (*MatchingIDs, error)
	delete     func(ids ...any) error
}

func exerciseMapped(t *testing.T, idx mappedIndex) {
	t.Helper()
	mug := product{"0198c7a2/7e5b+7c31", "Enamel Mug", "Camping mug", "Holds 350 ml", 7, "active", 12.5}
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	n, err := idx.upsert(mug)
	must(err)
	m, err := idx.upsert([]product{{UUID: "p-1", Name: "Item 1"}, {UUID: "p-2", Name: "Item 2"}, {UUID: "p-3", Name: "Item 3"}})
	must(err)
	if n != 1 || m != 3 {
		t.Fatalf("upsert counts %d %d", n, m)
	}
	var got product
	if ok, err := idx.getInto(mug.UUID, &got); !ok || err != nil || got != mug {
		t.Fatalf("round trip: %v %v %+v", ok, err, got)
	}
	res, err := idx.search("@name mug", &SearchOptions{IncludeDocs: true, Filter: Filter{"account_id": 7}})
	must(err)
	got = product{}
	must(res.Hits[0].DecodeDoc(&got))
	if res.Hits[0].Key != mug.UUID || got != mug {
		t.Fatalf("mapped search: %+v %+v", res.Hits[0], got)
	}
	for _, ask := range []bool{true, false} {
		res, err = idx.search("enamle mug", &SearchOptions{AllowTypos: ask})
		must(err)
		if len(res.Hits) != 1 || (len(res.SimilarWords) == 1) != ask || ask && !reflect.DeepEqual(res.SimilarWords[0], SimilarWords{"enamle", []string{"enamel"}}) {
			t.Fatalf("search with a typo, AllowTypos %v: %+v", ask, res)
		}
	}
	off, on := false, true
	res, err = idx.search("enamel mug", &SearchOptions{TypedWordsFirst: &off})
	must(err)
	if len(res.Hits) != 1 {
		t.Fatalf("TypedWordsFirst false: %+v", res)
	}
	if _, err = idx.search("mug", &SearchOptions{TypedWordsFirst: &on}); err == nil || !strings.Contains(err.Error(), "make the index again") {
		t.Fatalf("TypedWordsFirst true: %v", err)
	}
	for _, ask := range []bool{true, false} {
		res, err = idx.search("@name enamle mug", &SearchOptions{SuggestSpelling: ask})
		must(err)
		if len(res.Hits) != 1 || (res.DidYouMean == "@name enamel mug") != ask || !ask && res.DidYouMean != "" {
			t.Fatalf("search with a typo, SuggestSpelling %v: %+v", ask, res)
		}
	}
	res, err = idx.search("hiking", &SearchOptions{Explain: true})
	must(err)
	if why := res.NoHits; why == nil || why.Words[0] != (WordCount{"hiking", 0}) || !strings.HasPrefix(why.Reason, "no document has `hiking` in name") {
		t.Fatalf("a search without hits, explained: %+v", why)
	}
	if _, err = idx.search("@nme mug", &SearchOptions{StrictSyntax: true}); err == nil || !strings.Contains(err.Error(), "did you mean `@name`?") {
		t.Fatalf("a misspelled field with StrictSyntax: %v", err)
	}
	res, err = idx.search("mug missingword", &SearchOptions{DefaultOperator: "and"})
	must(err)
	if len(res.Hits) != 0 {
		t.Fatalf("DefaultOperator=and should require both words: %+v", res.Hits)
	}
	res, err = idx.search("enamel-mug", &SearchOptions{DefaultOperator: "and"})
	must(err)
	if len(res.Hits) != 1 || res.Hits[0].Key != mug.UUID {
		t.Fatalf("DefaultOperator=and should match hyphen-split words: %+v", res.Hits)
	}
	res, err = idx.search("enamel mu", &SearchOptions{DefaultOperator: "and", PrefixLastTerm: true})
	must(err)
	if len(res.Hits) != 1 || res.Hits[0].Key != mug.UUID {
		t.Fatalf("PrefixLastTerm should match trailing prefix: %+v", res.Hits)
	}
	res, err = idx.search("enamel mu ", &SearchOptions{DefaultOperator: "and", PrefixLastTerm: true})
	must(err)
	if len(res.Hits) != 0 {
		t.Fatalf("PrefixLastTerm should respect trailing space: %+v", res.Hits)
	}
	sorted := SearchOptions{
		Sort: []string{"-price", "id"}, Limit: 1,
		Facets: []Facet{{Field: "price", Buckets: []any{10}}},
	}
	res, err = idx.search("mug | item", &sorted)
	must(err)
	price := res.Facets["price"]
	if string(res.Next[0]) != "12.5" || len(price.Ranges) != 2 || price.Ranges[1].Count != 1 || price.WithoutValue != 3 {
		t.Fatalf("sorted and counted: %+v", res)
	}
	sorted.After = res.Next
	if res, err = idx.search("mug | item", &sorted); err != nil || string(res.Next[0]) != "null" {
		t.Fatalf("the page after a hit: %+v %v", res, err)
	}
	dear := Filter{"price": map[string]any{"min": 13}}
	if res, err = idx.search("mug", &SearchOptions{Filter: dear}); err != nil || len(res.Hits) != 0 {
		t.Fatalf("a range: %+v %v", res, err)
	}
	for account, want := range map[any]string{7: "[Enamel mug]", 8: "[]"} {
		got, err := idx.complete("Enamel mu", &CompleteOptions{Limit: 3, Filter: Filter{"account_id": account}})
		must(err)
		if fmt.Sprint(got) != want {
			t.Fatalf("complete for account %v: %v", account, got)
		}
	}
	if got, err := idx.complete("mu", nil); err != nil || fmt.Sprint(got) != "[mug]" {
		t.Fatalf("complete: %v %v", got, err)
	}
	if _, err := idx.complete("mu", &CompleteOptions{Filter: Filter{"account_id": nil}}); err == nil {
		t.Fatal("a nil filter value must fail closed in complete")
	}
	zero, two := uint64(0), uint64(2)
	for want, limit := range map[int]*uint64{0: &zero, 2: &two, 3: nil} {
		found, err := idx.searchIDs("item", &IDsOptions{Limit: limit})
		must(err)
		if len(found.Keys) != want || found.IDs != nil || found.TotalHits != 3 {
			t.Fatalf("%d of the matching IDs: %+v", want, found)
		}
	}
	found, err := idx.searchIDs("", &IDsOptions{Structured: map[string]any{"kind": "prefix", "prefix": "enam"}})
	if err != nil || fmt.Sprint(found.Keys) != "["+mug.UUID+"]" {
		t.Fatalf("all matching IDs: %+v %v", found, err)
	}
	if found, err = idx.searchIDs("nothing", nil); err != nil || len(found.Keys) != 0 || found.TotalHits != 0 {
		t.Fatalf("no matching IDs: %+v %v", found, err)
	}
	if _, err := idx.searchIDs("mug", &IDsOptions{Filter: Filter{"account_id": nil}}); err == nil {
		t.Fatal("a nil filter value must fail closed in SearchIDs")
	}
	if res, err = idx.search("mug", nil); err != nil || res.Hits[0].Key != mug.UUID {
		t.Fatalf("default search must return the string ID: %+v %v", res, err)
	}
	if _, err := idx.search("mug", &SearchOptions{Filter: Filter{"account_id": nil}}); err == nil {
		t.Fatal("a nil filter value must fail closed")
	}
	if ok, err := idx.update(mug.UUID, map[string]any{"state": "sold"}); !ok || err != nil {
		t.Fatalf("update: %v %v", ok, err)
	}
	mug.State = "sold"
	got = product{}
	if _, err := idx.getInto(mug.UUID, &got); err != nil || got != mug {
		t.Fatalf("update must keep other fields: %+v %v", got, err)
	}
	if ok, err := idx.update("none", map[string]any{"price": 1}); ok || err != nil {
		t.Fatalf("update of a missing document: %v %v", ok, err)
	}
	rep, err := idx.updateMany([]map[string]any{{"uuid": "p-1", "price": 2}, {"uuid": "none", "price": 1}})
	if err != nil || rep.Count != 1 || len(rep.Missing) != 1 || rep.Missing[0] != "none" {
		t.Fatalf("updateMany: %+v %v", rep, err)
	}
	sr, err := idx.sync([]product{mug, {UUID: "p-2", Name: "Item 2"}, {UUID: "p-9", Name: "Item 9"}}, nil)
	if err != nil || *sr != (SyncReport{Written: 1, Unchanged: 2, Deleted: 2}) {
		t.Fatalf("sync: %+v %v", sr, err)
	}
	if _, err := idx.sync([]product{}, nil); err == nil || !strings.Contains(err.Error(), "allow_empty") {
		t.Fatalf("empty sync must be refused: %v", err)
	}
	if _, err := idx.upsert(map[string]any{"uuid": "x", "nmae": "typo"}); err == nil || !strings.Contains(err.Error(), "did you mean `name`") {
		t.Fatalf("typo hint: %v", err)
	}
	must(idx.delete("p-2", "p-9"))
	if ok, err := idx.getInto("p-2", &got); ok || err != nil {
		t.Fatalf("deleted document: %v %v", ok, err)
	}
}

func TestSearchHitKeepsItsJSONShape(t *testing.T) {
	for _, in := range []string{
		`{"id":7,"score":1.5,"doc":{"id":7,"title":"x"}}`,
		`{"id":"a-1","score":2,"snippet":"s","highlighted_title":"t"}`,
	} {
		var h SearchHit
		if err := json.Unmarshal([]byte(in), &h); err != nil {
			t.Fatal(err)
		}
		out, err := json.Marshal(h)
		if err != nil || string(out) != in {
			t.Fatalf("got %s err=%v, want %s", out, err, in)
		}
	}
}

func TestSyncRefusesAnEmptyFilter(t *testing.T) {
	if err := checkSyncFilter(Filter{}); err == nil {
		t.Fatal("an empty filter must be refused")
	}
	if err := checkSyncFilter(Filter{"shop": 0}); err != nil {
		t.Fatal(err)
	}
}

func TestHealthNamesTheIndexesThatAreNotServed(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"ok":true,"version":"1","indexes":["a"],"stale":["a"],"upgrading":["b"],"outdated":["c","d"]}`))
	}))
	defer server.Close()
	client := NewTalonHttpClient(server.URL)
	defer client.Close()
	health, err := client.Health(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	got := [][]string{health.Indexes, health.Stale, health.Upgrading, health.Outdated}
	if want := [][]string{{"a"}, {"a"}, {"b"}, {"c", "d"}}; !reflect.DeepEqual(got, want) {
		t.Fatalf("got %v", got)
	}
}

func TestFieldsKeepTheirOrder(t *testing.T) {
	raw := `{"uuid":"text_id code","name":{"is":"title","weight":0.5},"brand":"filter","a":"keep"}`
	var fields Fields
	if err := json.Unmarshal([]byte(raw), &fields); err != nil {
		t.Fatal(err)
	}
	again, err := json.Marshal(Schema{Fields: fields})
	if err != nil || string(again) != `{"fields":`+raw+`}` {
		t.Fatalf("%s %v", again, err)
	}
	if fields.with("code") != "uuid" || fields.with("customer") != "" {
		t.Fatalf("%+v", fields)
	}
}

type delayedRequests []*http.Request

func (requests *delayedRequests) RoundTrip(r *http.Request) (*http.Response, error) {
	*requests = append(*requests, r)
	resp := &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(strings.NewReader("{}")), Request: r}
	if r.URL.Path != "/again" {
		resp.StatusCode = http.StatusTemporaryRedirect
		resp.Header.Set("Location", "/again")
		r.Body.Close()
	}
	return resp, nil
}

func TestBatchBodiesSurviveEarlyResponseAndRedirect(t *testing.T) {
	var requests delayedRequests
	c := NewTalonHttpClient("http://example.invalid", WithHTTPClient(&http.Client{Transport: &requests}))
	docs := make([]int, maxBatchDocs+1)
	for i := range docs {
		docs[i] = i
	}
	if _, err := c.Upsert(context.Background(), "test", docs); err != nil {
		t.Fatal(err)
	}
	if len(requests) != 4 {
		t.Fatal(len(requests))
	}
	for i, r := range requests {
		part := docs[:maxBatchDocs]
		if i >= 2 {
			part = docs[maxBatchDocs:]
		}
		want, err := json.Marshal(part)
		if err != nil {
			t.Fatal(err)
		}
		body, err := r.GetBody()
		if err != nil {
			t.Fatal(err)
		}
		for _, reader := range []io.ReadCloser{r.Body, body} {
			got, err := io.ReadAll(reader)
			reader.Close()
			if err != nil || !bytes.Equal(got, want) {
				t.Fatalf("body of request %d changed, got %d bytes, want %d, err %v", i, len(got), len(want), err)
			}
		}
	}
}

type fixedReply string

func (s fixedReply) RoundTrip(r *http.Request) (*http.Response, error) {
	if r.Body != nil {
		r.Body.Close()
	}
	return &http.Response{StatusCode: 200, Body: io.NopCloser(strings.NewReader(string(s))), Request: r}, nil
}

func TestSearchReplyMatchesIndividualHits(t *testing.T) {
	for _, raw := range []string{
		`{}`, `{"hits":[]}`, `{"hits":null}`,
		`{"hits":[{"index":"a","id":18446744073709551615,"doc":{"id":7,"title":"a","extra":true},"score":1.25,"snippet":"s","highlighted_title":"t","explanation":{"foo":1}},{"index":"b","id":"a-1","doc":{"id":"a-1"}},{"id":0},{"id":null,"doc":null}],"total_hits":4,"next":[1,"x"],"profile":{},"corrected":[],"did_you_mean":"b","facets":{},"no_hits":{}}`,
		`{"hits":[{"id":2,"doc":"x"},{"id":3,"doc":{"id":4,"body":7}}]}`,
		`{"hits":[{"id":1,"snippet":"s"}],"hits":[{"id":2}]}`,
		`{"hits":[{}]}`, `{"hits":[{"id":-1}]}`, `{"hits":[{"id":1.5}]}`, `{"hits":[{"id":18446744073709551616}]}`,
		`{"hits":[{"id":3,"score":"wrong"}]}`, `{"hits":[null]}`, `{"hits":false}`, `{"hits":`,
	} {
		var want SearchResponse
		err := json.Unmarshal([]byte(raw), &want)
		c := NewTalonHttpClient("http://example.invalid", WithHTTPClient(&http.Client{Transport: fixedReply(raw)}))
		got, e := c.SearchIndexes(context.Background(), []string{"a", "b"}, "test", nil)
		if fmt.Sprint(e) != fmt.Sprint(err) || (e == nil && !reflect.DeepEqual(got, &want)) {
			t.Fatalf("%s: got %+v, %v; want %+v, %v", raw, got, e, want, err)
		}
		multi := `{"results":[{},` + raw + `]}`
		var answers MultiSearchResponse
		err = json.Unmarshal([]byte(multi), &answers)
		c = NewTalonHttpClient("http://example.invalid", WithHTTPClient(&http.Client{Transport: fixedReply(multi)}))
		batch, e := c.MultiSearch(context.Background(), "test", nil)
		if fmt.Sprint(e) != fmt.Sprint(err) || (e == nil && !reflect.DeepEqual(batch, &answers)) {
			t.Fatalf("multi %s: got %+v, %v; want %+v, %v", raw, batch, e, answers, err)
		}
	}
}

func TestSchemaRequireCustomerFilterJSON(t *testing.T) {
	raw, err := json.Marshal(Schema{
		Fields:                Fields{{Name: "title", Is: "title"}, {Name: "shop", Is: "customer"}},
		RequireCustomerFilter: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(raw), `"require_customer_filter":true`) {
		t.Fatalf("expected require_customer_filter in %s", raw)
	}
	var decoded Schema
	if err := json.Unmarshal(raw, &decoded); err != nil {
		t.Fatal(err)
	}
	if !decoded.RequireCustomerFilter {
		t.Fatalf("expected RequireCustomerFilter=true, got %+v", decoded)
	}
	plain, err := json.Marshal(Schema{Fields: Fields{{Name: "title", Is: "title"}}})
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(plain), "require_customer_filter") {
		t.Fatalf("unexpected require_customer_filter when false: %s", plain)
	}
}

func TestParseReadOnlyCustomerConfigStrictBooleans(t *testing.T) {
	for _, bad := range []string{`"true"`, `"false"`, `1`, `null`} {
		raw := json.RawMessage(`{"fields":{"title":"title","shop":"customer"},"require_customer_filter":` + bad + `}`)
		if _, _, err := parseReadOnlyCustomerConfig(raw); err == nil || !strings.Contains(err.Error(), "must be a boolean") {
			t.Fatalf("bad=%s: expected boolean error, got %v", bad, err)
		}
	}
	req, field, err := parseReadOnlyCustomerConfig(json.RawMessage(`{"fields":{"title":"title","shop":"customer"},"require_customer_filter":true}`))
	if err != nil || !req || field != "shop" {
		t.Fatalf("true: got req=%v field=%q err=%v", req, field, err)
	}
	for _, raw := range []string{
		`{"fields":{"title":"title","shop":"customer"},"require_customer_filter":false}`,
		`{"fields":{"title":"title","shop":"customer"}}`,
	} {
		req, field, err := parseReadOnlyCustomerConfig(json.RawMessage(raw))
		if err != nil || req || field != "" {
			t.Fatalf("%s: got req=%v field=%q err=%v", raw, req, field, err)
		}
	}
}

func TestStatsDecodesWriterHealthLosslessly(t *testing.T) {
	raw := `{"ok":true,"name":"articles","schema":{},"documents":1,"meta":{"doc_count":1},"l0_docs":0,"segment_count":1,"writer_health":{"state":"ready","heartbeat_ms":1700000005000,"last_sync_ms":1700000004000,"source_lsn":"9007199254741523"}}`
	c := NewTalonHttpClient("http://example.invalid", WithHTTPClient(&http.Client{Transport: fixedReply(raw)}))
	stats, err := c.Stats(context.Background(), "articles")
	if err != nil {
		t.Fatalf("Stats failed: %v", err)
	}
	want := &WriterHealth{
		State:       "ready",
		HeartbeatMs: 1700000005000,
		LastSyncMs:  1700000004000,
		SourceLSN:   9007199254741523,
	}
	if !reflect.DeepEqual(stats.WriterHealth, want) {
		t.Fatalf("got %+v, want %+v", stats.WriterHealth, want)
	}

	unset := `{"ok":true,"name":"articles","schema":{},"documents":1,"meta":{"doc_count":1},"l0_docs":0,"segment_count":1}`
	c = NewTalonHttpClient("http://example.invalid", WithHTTPClient(&http.Client{Transport: fixedReply(unset)}))
	stats, err = c.Stats(context.Background(), "articles")
	if err != nil {
		t.Fatalf("Stats unset failed: %v", err)
	}
	if stats.WriterHealth != nil {
		t.Fatalf("expected nil WriterHealth, got %+v", stats.WriterHealth)
	}
}
