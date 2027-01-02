//go:build cgo

package talonsearch

import (
	"encoding/binary"
	"io/fs"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestNativeIndexAndLiveShmSync(t *testing.T) {
	idxDir := filepath.Join(t.TempDir(), "articles")
	writer, err := OpenOrCreateNative(idxDir, &NativeOptions{
		Schema: &Schema{
			Fields:   articleFields,
			Language: "english",
			Synonyms: [][]string{{"writeup", "disciplinary"}},
		},
	})
	if err != nil {
		t.Fatalf("OpenOrCreateNative failed: %v", err)
	}
	defer writer.Close()

	// Single-writer OS lock refuses second writable handle
	if _, err := OpenNative(idxDir, nil); err == nil {
		t.Fatal("expected writer.lock to reject second writable handle")
	}

	// Zero-IPC live reader synced via state.shm
	live, err := OpenReadOnlyLive(idxDir, nil)
	if err != nil {
		t.Fatalf("OpenReadOnlyLive failed: %v", err)
	}
	defer live.Close()

	n, err := writer.Upsert([]article{
		{ID: 1, TenantID: 7, Category: "law", Status: "active", Year: 2026, Code: "LAW-001", Title: "Paid Family Leave", Body: "Registered nurses qualify for paid family leave."},
		{ID: 2, TenantID: 7, Category: "form", Status: "active", Year: 2025, Code: "MCQUEEN-02", Title: "Disciplinary Warning Form", Body: "Formal coaching and disciplinary documentation."},
	})
	if err != nil || n != 2 {
		t.Fatalf("Upsert got n=%d err=%v", n, err)
	}

	fast, err := live.Search("family | leave", &SearchOptions{
		Limit:          10,
		Filter:         Filter{"tenant_id": 7, "status": "active"},
		NeedExactTotal: true,
	})
	if err != nil || len(fast.Hits) != 1 || fast.Hits[0].ID != 1 || fast.TotalHits != 1 {
		t.Fatalf("fast Search unexpected: %+v err=%v", fast, err)
	}
	_, err = live.Search(`"`+strings.Repeat("family ", 257)+`"`, nil)
	if err == nil || !strings.Contains(err.Error(), "the most is 256") {
		t.Fatalf("expected a phrase of 257 words to be refused, got %v", err)
	}

	forms, err := CreateEmptyNative(filepath.Join(t.TempDir(), "forms"), &NativeOptions{Schema: &Schema{TypedWordsFirst: true}})
	if err != nil {
		t.Fatal(err)
	}
	defer forms.Close()
	if _, err := forms.Upsert([]map[string]any{{"id": 1, "title": "jumps"}, {"id": 2, "title": "jumping"}}); err != nil {
		t.Fatal(err)
	}
	off, on, limit := false, true, uint64(500)
	for _, c := range []struct {
		asked *bool
		first uint64
	}{{nil, 2}, {&on, 2}, {&off, 1}} {
		for _, timeout := range []*uint64{nil, &limit} {
			found, err := forms.Search("jumping", &SearchOptions{TypedWordsFirst: c.asked, SearchTimeoutMS: timeout})
			if err != nil || len(found.Hits) != 2 || found.Hits[0].ID != c.first {
				t.Fatalf("TypedWordsFirst %v unexpected: %+v err=%v", c.asked, found, err)
			}
		}
	}

	noLimit := uint64(0)
	typo, err := live.Search("famliy", &SearchOptions{AllowTypos: true, SearchTimeoutMS: &noLimit})
	if err != nil || len(typo.Hits) != 1 || len(typo.SimilarWords) != 1 || typo.SimilarWords[0].Similar[0] != "family" {
		t.Fatalf("Search with a typo unexpected: %+v err=%v", typo, err)
	}
	meant, err := live.Search("famliy", &SearchOptions{SuggestSpelling: true})
	if err != nil || len(meant.Hits) != 0 || meant.DidYouMean != "family" {
		t.Fatalf("suggested spelling unexpected: %+v err=%v", meant, err)
	}

	// Multi-tenant isolation on fast path
	other, err := live.Search("family | leave", &SearchOptions{
		Limit:          10,
		Filter:         Filter{"tenant_id": 99, "status": "active"},
		NeedExactTotal: true,
	})
	if err != nil || other.TotalHits != 0 || len(other.Hits) != 0 {
		t.Fatalf("expected 0 hits for tenant 99, got %+v err=%v", other, err)
	}

	// A customer can be nil by mistake, which must not mean every tenant.
	_, err = live.Search("family", &SearchOptions{Filter: Filter{"tenant_id": nil}})
	if err == nil || !strings.Contains(err.Error(), "filter `tenant_id` has no value") {
		t.Fatalf("a nil customer must be refused, got %v", err)
	}

	// Compact + verify state.shm swap with highlight & include_docs
	if err := writer.Persist(); err != nil {
		t.Fatalf("Persist failed: %v", err)
	}
	if _, err := writer.Compact(1); err != nil {
		t.Fatalf("Compact failed: %v", err)
	}
	after, err := live.Search(`"paid family leave"`, &SearchOptions{
		Highlight:   true,
		IncludeDocs: true,
	})
	if err != nil || len(after.Hits) != 1 || after.Hits[0].ID != 1 || !strings.Contains(after.Hits[0].Snippet, "<mark>") || !strings.Contains(after.Hits[0].HighlightedTitle, "<mark>") || !strings.Contains(string(after.Hits[0].RawDoc), "LAW-001") {
		t.Fatalf("post-compact live Search unexpected: %+v err=%v", after, err)
	}

	if err := writer.Delete(2); err != nil {
		t.Fatalf("Delete failed: %v", err)
	}
	doc2, err := live.GetDoc(2)
	if err != nil || doc2 != nil {
		t.Fatalf("expected nil after delete, got %+v err=%v", doc2, err)
	}
	docs, err := live.GetDocs([]uint64{1, 2})
	if err != nil || len(docs) != 2 || docs[0] == nil || docs[1] != nil {
		t.Fatalf("GetDocs unexpected: %+v err=%v", docs, err)
	}
	ms, err := live.MultiSearch([]MultiSearchItem{{Q: "family", SearchOptions: SearchOptions{IncludeDocs: true}}})
	if err != nil || len(ms.Results) != 1 || len(ms.Results[0].Hits) != 1 {
		t.Fatalf("MultiSearch unexpected: %+v err=%v", ms, err)
	}

	// Idempotent double-close
	live.Close()
	live.Close()
}

func TestAFilterMeansTheSameWithoutJSON(t *testing.T) {
	filters := []Filter{nil, {}, {"shop": 7, "status": "active"}}
	for _, name := range []string{"shop", "status", "year", "title", "nothing", ""} {
		for _, v := range []any{nil, "", " ", "active", "a\x00b", "7", 0, 7, uint32(7), uint64(1 << 32), -1, 1.5, true, []int{}, []int{7}, []string{"active"}, map[string]any{"min": 2024}} {
			filters = append(filters, Filter{name: v})
		}
	}
	listed := Fields{{Name: "status", Is: "filter"}, {Name: "title", Is: "title"}, {Name: "year", Is: "number"}}
	for n, fields := range []Fields{listed, append(listed, Field{Name: "shop", Is: "customer"})} {
		idx, err := OpenOrCreateNative(filepath.Join(t.TempDir(), "filters"), &NativeOptions{Schema: &Schema{Fields: fields}})
		if err != nil {
			t.Fatal(err)
		}
		defer idx.Close()
		for i, row := range [][2]any{{"active", 7}, {"acme", 8}, {"", 0}, {"true", 1}} {
			doc := map[string]any{"id": i, "title": "alpha", "year": 2023 + i%2, "status": row[0]}
			if n > 0 {
				doc["shop"] = row[1]
			}
			if _, err := idx.Upsert(doc); err != nil {
				t.Fatal(err)
			}
		}
		// The type of Filter lets only a request of your own have one that is no object.
		for _, f := range []any{"", "status", 0, 7, false, true, []any{}, []any{7}} {
			_, err := idx.SearchStructured(map[string]any{"query": map[string]any{"kind": "match_all"}, "filter": f})
			if err == nil || !strings.Contains(err.Error(), "`filter` must be an object") {
				t.Errorf("index %d, filter %#v: %v", n, f, err)
			}
		}
		for _, f := range filters {
			// Up to 256 hits come without JSON.
			fast, fastErr := idx.Search("alpha", &SearchOptions{Filter: f, Limit: 256})
			slow, slowErr := idx.Search("alpha", &SearchOptions{Filter: f, Limit: 257})
			if !reflect.DeepEqual(fast, slow) || !reflect.DeepEqual(fastErr, slowErr) {
				t.Errorf("index %d, filter %+v: got %+v %v, want %+v %v", n, f, fast, fastErr, slow, slowErr)
			}
		}
		if found, err := idx.Search("alpha", &SearchOptions{Filter: Filter{"shop": 7}}); n > 0 && (err != nil || found.TotalHits != 1) || n == 0 && err == nil {
			t.Errorf("index %d: %+v %v", n, found, err)
		}
	}
}

type closing struct{ index *TalonNativeIndex }

func (c closing) MarshalJSON() ([]byte, error) {
	c.index.Close()
	return []byte(`"active"`), nil
}

func TestAValueCanCloseTheIndexWhileItBecomesJSON(t *testing.T) {
	for _, limit := range []int{256, 257} {
		idx, err := OpenOrCreateNative(t.TempDir(), &NativeOptions{Schema: &Schema{Fields: Fields{{Name: "status", Is: "filter"}}}})
		if err != nil {
			t.Fatal(err)
		}
		done := make(chan error, 1)
		go func() {
			_, err := idx.Search("*", &SearchOptions{Limit: limit, Filter: Filter{"status": closing{idx}}})
			done <- err
		}()
		select {
		case err := <-done:
			if err == nil || err.Error() != "TalonNativeIndex has been closed" {
				t.Errorf("limit %d: %v", limit, err)
			}
		case <-time.After(10 * time.Second):
			t.Fatal("the search waits for itself")
		}
	}
}

func TestASearchThatFailedIsNotRunAgain(t *testing.T) {
	idx, err := OpenOrCreateNative(t.TempDir(), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer idx.Close()
	body := "tea " + strings.Repeat("mug ", 500)
	docs := make([]map[string]any, 6000)
	for i := range docs {
		docs[i] = map[string]any{"id": i, "body": body}
	}
	if _, err := idx.Upsert(docs); err != nil {
		t.Fatal(err)
	}
	// It is stopped after two seconds, and a second one would be too.
	started := time.Now()
	_, err = idx.Search(`"`+strings.Repeat("mug ", 200)+`tea"~32`, nil)
	if err == nil || !strings.Contains(err.Error(), "`search_timeout_ms`") || time.Since(started) > 3500*time.Millisecond {
		t.Errorf("after %v: %v", time.Since(started), err)
	}
}

func TestNativeSearchesOfSeveralIndexes(t *testing.T) {
	table := readSeveralTable(t)
	opened := map[string]*TalonNativeIndex{}
	for name, index := range table.Indexes {
		idx, err := CreateEmptyNative(filepath.Join(t.TempDir(), name), &NativeOptions{Schema: &index.Schema})
		if err != nil {
			t.Fatal(err)
		}
		defer idx.Close()
		if _, err := idx.Upsert(index.Docs); err != nil {
			t.Fatal(err)
		}
		opened[name] = idx
	}
	named := func(names []string) []NamedIndex {
		indexes := []NamedIndex{}
		for _, name := range names {
			indexes = append(indexes, NamedIndex{Name: name, Index: opened[name]})
		}
		return indexes
	}
	exerciseSeveral(t, table, severalCalls{
		search: func(indexes []string, q string, o *SearchOptions) (*SearchResponse, error) {
			return SearchIndexesNative(named(indexes), q, o)
		},
		structured: func(indexes []string, r map[string]any) (*SearchResponse, error) {
			return SearchIndexesStructuredNative(named(indexes), r)
		},
		complete: func(indexes []string, q string, o *CompleteOptions) ([]string, error) {
			return CompleteIndexesNative(named(indexes), q, o)
		},
	}, false)

	// One index under two names is two indexes, as the engine cannot tell.
	same := opened["y2025"]
	twice, err := SearchIndexesNative([]NamedIndex{{"a", same}, {"b", same}}, "policy", nil)
	if err != nil || len(twice.Hits) != 2 {
		t.Fatalf("%+v, %v", twice, err)
	}
	same.Close()
	if _, err := SearchIndexesNative(named([]string{"y2026", "y2025"}), "policy", nil); err == nil || !strings.Contains(err.Error(), "'y2025' has been closed") {
		t.Fatal(err)
	}
}

func TestCombinedSearch(t *testing.T) {
	idx, err := OpenOrCreateNative(filepath.Join(t.TempDir(), "combined"), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer idx.Close()
	for id, title := range []string{"paid leave", "paid leave for nurses", "leave paid"} {
		if _, err := idx.Upsert(map[string]any{"id": id, "title": title}); err != nil {
			t.Fatal(err)
		}
	}
	phrase := map[string]any{"kind": "phrase", "terms": []string{"paid", "leave"}}
	nurse := map[string]any{"kind": "prefix", "prefix": "nurs"}
	cut := map[string]any{"kind": "phrase", "terms": []string{"id", "lea"}, "open_start": true, "open_end": true}
	if found, err := idx.SearchStructured(map[string]any{"query": cut}); err != nil || len(found.Hits) != 2 {
		t.Errorf("a cut phrase: %v, %v", found, err)
	}
	for list, want := range map[string][]uint64{"all": {1}, "none": {0}, "prefer": {1, 0}} {
		query := map[string]any{"kind": "combined", "all": []any{phrase}}
		if list == "all" {
			query["all"] = []any{phrase, nurse}
		} else {
			query[list] = []any{nurse}
		}
		found, err := idx.SearchStructured(map[string]any{"query": query})
		if err != nil {
			t.Fatal(err)
		}
		var ids []uint64
		for _, hit := range found.Hits {
			ids = append(ids, hit.ID)
		}
		if !reflect.DeepEqual(ids, want) {
			t.Errorf("%s: got %v, want %v", list, ids, want)
		}
	}
	if _, err := idx.SearchStructured(map[string]any{"query": map[string]any{"kind": "combined"}}); err == nil {
		t.Error("an empty combined search passed")
	}
}

func TestNativeMappedDocuments(t *testing.T) {
	idx, err := OpenOrCreateNative(filepath.Join(t.TempDir(), "products"), &NativeOptions{Schema: productSchema})
	if err != nil {
		t.Fatal(err)
	}
	defer idx.Close()
	exerciseMapped(t, mappedIndex{
		upsert: idx.Upsert, update: idx.Update, updateMany: idx.UpdateMany, sync: idx.Sync,
		getInto: idx.GetInto, search: idx.Search, complete: idx.Complete, searchIDs: idx.SearchIDs, delete: idx.Delete,
	})
}

func TestOpenFromConfig(t *testing.T) {
	config := filepath.Join(t.TempDir(), "talonsearch.json")
	raw := `{"data_dir": "data", "indexes": {"products": {"fields": {"name": "title", "price": "keep"}, "source": {"url": "$X", "table": "t"}}}}`
	if err := os.WriteFile(config, []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}
	idx, err := OpenFromConfig("products", config)
	if err != nil {
		t.Fatal(err)
	}
	defer idx.Close()
	if _, err := idx.Upsert(map[string]any{"id": 1, "name": "Mug", "price": 3}); err != nil {
		t.Fatal(err)
	}
	reader, err := OpenReadOnlyFromConfig("products", config)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	var got struct {
		Name  string `json:"name"`
		Price int    `json:"price"`
	}
	if ok, err := reader.GetInto(1, &got); !ok || err != nil || got.Name != "Mug" || got.Price != 3 {
		t.Fatalf("got %+v ok=%v err=%v", got, ok, err)
	}
}

func TestOpenReadOnlyFromConfigNullFields(t *testing.T) {
	config := filepath.Join(t.TempDir(), "talonsearch.json")
	if err := os.WriteFile(config, []byte(`{"data_dir": "data", "indexes": {"shops": {"fields": null}}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	writer, err := OpenFromConfig("shops", config)
	if err != nil {
		t.Fatal(err)
	}
	defer writer.Close()
	r, err := OpenReadOnlyFromConfig("shops", config)
	if err != nil {
		t.Fatal(err)
	}
	r.Close()
}

func TestOpenReadOnlyFromConfigPrivateField(t *testing.T) {
	dir := t.TempDir()
	config := filepath.Join(dir, "talonsearch.json")
	build := func(notes string) {
		raw := `{"data_dir": "data", "indexes": {"shops": {"fields": {"name": "title", "notes": "` + notes + `"}}}}`
		if err := os.WriteFile(config, []byte(raw), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	create := func() {
		writer, err := OpenFromConfig("shops", config)
		if err != nil {
			t.Fatal(err)
		}
		writer.Close()
	}
	build("text")
	create()
	build("private")
	if r, err := OpenReadOnlyFromConfig("shops", config); err == nil {
		r.Close()
		t.Fatal("opened an index from before a field was private")
	} else if !strings.Contains(err.Error(), "before `notes` was `private`") {
		t.Fatal(err)
	}
	if err := os.RemoveAll(filepath.Join(dir, "data")); err != nil {
		t.Fatal(err)
	}
	create()
	r, err := OpenReadOnlyFromConfig("shops", config)
	if err != nil {
		t.Fatal(err)
	}
	r.Close()
}

func TestOpenReadOnlyFromConfigRequireCustomerFilter(t *testing.T) {
	dir := t.TempDir()
	config := filepath.Join(dir, "talonsearch.json")
	openCfg := `{"data_dir": "data", "indexes": {"shops": {"fields": {"name": "title", "shop": "customer"}}}}`
	if err := os.WriteFile(config, []byte(openCfg), 0o600); err != nil {
		t.Fatal(err)
	}
	writer, err := OpenFromConfig("shops", config)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := writer.Upsert(map[string]any{"id": 1, "name": "Mug", "shop": 7}); err != nil {
		writer.Close()
		t.Fatal(err)
	}
	writer.Close()

	strictCfg := `{"data_dir": "data", "indexes": {"shops": {"fields": {"name": "title", "shop": "customer"}, "require_customer_filter": true}}}`
	if err := os.WriteFile(config, []byte(strictCfg), 0o600); err != nil {
		t.Fatal(err)
	}
	if r, err := OpenReadOnlyFromConfig("shops", config); err == nil {
		r.Close()
		t.Fatal("expected OpenReadOnlyFromConfig to reject index built without require_customer_filter")
	} else if !strings.Contains(err.Error(), "without `require_customer_filter`") {
		t.Fatalf("unexpected error: %v", err)
	}

	// Rebuild with strict schema and confirm OpenReadOnlyFromConfig succeeds and enforces customer filter.
	if err := os.RemoveAll(filepath.Join(dir, "data", "shops")); err != nil {
		t.Fatal(err)
	}
	strictWriter, err := OpenFromConfig("shops", config)
	if err != nil {
		t.Fatal(err)
	}
	defer strictWriter.Close()
	if _, err := strictWriter.Upsert([]map[string]any{
		{"id": 1, "name": "Mug", "shop": 7},
		{"id": 2, "name": "Mug", "shop": 8},
	}); err != nil {
		t.Fatal(err)
	}
	reader, err := OpenReadOnlyFromConfig("shops", config)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	if _, err := reader.Search("mug", nil); err == nil || !strings.Contains(err.Error(), "require_customer_filter") {
		t.Fatalf("expected unscoped search to fail, got %v", err)
	}
	res, err := reader.Search("mug", &SearchOptions{Filter: Filter{"shop": 7}})
	if err != nil || len(res.Hits) != 1 || res.Hits[0].ID != 1 {
		t.Fatalf("scoped search got %+v err=%v", res, err)
	}

	// Swapped customer/filter field roles must be rejected on read-only open until rebuilt.
	swapCfgPath := filepath.Join(dir, "swap.json")
	regionCfg := `{"data_dir": "swap_data", "indexes": {"items": {"fields": {"name": "title", "region": "customer", "shop": "filter"}, "require_customer_filter": true}}}`
	if err := os.WriteFile(swapCfgPath, []byte(regionCfg), 0o600); err != nil {
		t.Fatal(err)
	}
	regionWriter, err := OpenFromConfig("items", swapCfgPath)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := regionWriter.Upsert(map[string]any{"id": 1, "name": "Mug", "region": 1, "shop": "7"}); err != nil {
		regionWriter.Close()
		t.Fatal(err)
	}
	regionWriter.Close()

	shopCfg := `{"data_dir": "swap_data", "indexes": {"items": {"fields": {"name": "title", "shop": "customer", "region": "filter"}, "require_customer_filter": true}}}`
	if err := os.WriteFile(swapCfgPath, []byte(shopCfg), 0o600); err != nil {
		t.Fatal(err)
	}
	if r, err := OpenReadOnlyFromConfig("items", swapCfgPath); err == nil {
		r.Close()
		t.Fatal("expected OpenReadOnlyFromConfig to reject swapped customer field")
	} else if !strings.Contains(err.Error(), "customer field `region`, not `shop`") {
		t.Fatalf("unexpected error: %v", err)
	}

	if err := os.RemoveAll(filepath.Join(dir, "swap_data", "items")); err != nil {
		t.Fatal(err)
	}
	shopWriter, err := OpenFromConfig("items", swapCfgPath)
	if err != nil {
		t.Fatal(err)
	}
	defer shopWriter.Close()
	if _, err := shopWriter.Upsert([]map[string]any{
		{"id": 1, "name": "Mug", "shop": 7, "region": "west"},
		{"id": 2, "name": "Mug", "shop": 8, "region": "west"},
	}); err != nil {
		t.Fatal(err)
	}
	shopReader, err := OpenReadOnlyFromConfig("items", swapCfgPath)
	if err != nil {
		t.Fatal(err)
	}
	defer shopReader.Close()
	res, err = shopReader.Search("mug", &SearchOptions{Filter: Filter{"shop": 7}})
	if err != nil || len(res.Hits) != 1 || res.Hits[0].ID != 1 {
		t.Fatalf("rebuilt scoped search got %+v err=%v", res, err)
	}

	// Malformed require_customer_filter values must fail strictly; bool and omitted succeed.
	for _, bad := range []string{`"true"`, `"false"`, `1`, `null`} {
		raw := `{"data_dir": "swap_data", "indexes": {"items": {"fields": {"name": "title", "shop": "customer", "region": "filter"}, "require_customer_filter": ` + bad + `}}}`
		if err := os.WriteFile(swapCfgPath, []byte(raw), 0o600); err != nil {
			t.Fatal(err)
		}
		if r, err := OpenReadOnlyFromConfig("items", swapCfgPath); err == nil {
			r.Close()
			t.Fatalf("expected malformed require_customer_filter=%s to fail", bad)
		} else if !strings.Contains(err.Error(), "must be a boolean") {
			t.Fatalf("malformed %s unexpected error: %v", bad, err)
		}
	}
	for _, suffix := range []string{`, "require_customer_filter": false`, ``} {
		raw := `{"data_dir": "swap_data", "indexes": {"items": {"fields": {"name": "title", "shop": "customer", "region": "filter"}` + suffix + `}}}`
		if err := os.WriteFile(swapCfgPath, []byte(raw), 0o600); err != nil {
			t.Fatal(err)
		}
		okReader, err := OpenReadOnlyFromConfig("items", swapCfgPath)
		if err != nil {
			t.Fatalf("valid config (%s) failed: %v", suffix, err)
		}
		okReader.Close()
	}
}

func TestOpenFromConfigDropsNoSetting(t *testing.T) {
	open := func(settings string) (*TalonNativeIndex, error) {
		config := filepath.Join(t.TempDir(), "talonsearch.json")
		if err := os.WriteFile(config, []byte(`{"indexes": {"products": `+settings+`}}`), 0o600); err != nil {
			t.Fatal(err)
		}
		return OpenFromConfig("products", config)
	}
	for _, unknown := range []string{"langage", "Language"} {
		idx, err := open(`{"` + unknown + `": "none"}`)
		if err == nil {
			idx.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "unknown setting `"+unknown+"`") {
			t.Errorf("%s: got %v", unknown, err)
		}
	}
	idx, err := open(`{"fields": {"body": {"is": "text", "weight": 0.5}}}`)
	if err != nil {
		t.Fatal(err)
	}
	defer idx.Close()
	stats, err := idx.Stats()
	if err != nil {
		t.Fatal(err)
	}
	if body := stats.Schema.Fields[1]; body.Name != "body" || body.Weight == nil || *body.Weight != 0.5 {
		t.Errorf("got %+v", stats.Schema)
	}
}

func TestLibraryPathFromTheEnvironment(t *testing.T) {
	missing := filepath.Join(t.TempDir(), "missing.so")
	t.Setenv("TALONSEARCH_LIB_PATH", missing)
	_, err := OpenNative(t.TempDir(), nil)
	if err == nil || !strings.Contains(err.Error(), "TALONSEARCH_LIB_PATH") || !strings.Contains(err.Error(), missing) {
		t.Fatalf("got %v", err)
	}
	t.Setenv("TALONSEARCH_LIB_PATH", "")
	if path, err := resolveLibPath(""); err != nil || !strings.Contains(path, "talonsearch_ffi") {
		t.Fatalf("got %q, %v", path, err)
	}
}

func TestLibraryIsNotTakenFromTheCurrentFolder(t *testing.T) {
	module, err := filepath.Abs("bompus/talonsearch/packages/go@v0.1.0/native.go")
	if err != nil {
		t.Fatal(err)
	}
	// The first is what runtime.Caller says in a program that was built with -trimpath.
	for _, srcFile := range []string{"github.com/bompus/talonsearch/packages/go/native.go", module} {
		if got := inCheckout(srcFile, "lib.so"); got != nil {
			t.Errorf("%s: got %q", srcFile, got)
		}
	}
	_, srcFile, _, _ := runtime.Caller(0)
	if got := inCheckout(srcFile, "lib.so"); filepath.IsAbs(srcFile) && len(got) != 2 {
		t.Errorf("got %q", got)
	}
}

func TestUpgradeOfAnEarlierVersion(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "old")
	from := filepath.FromSlash("../../crates/talonsearch-core/tests/formats/3/index")
	err := filepath.WalkDir(from, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		to := filepath.Join(dir, strings.TrimPrefix(path, from))
		if entry.IsDir() {
			return os.MkdirAll(to, 0o755)
		}
		bytes, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		return os.WriteFile(to, bytes, 0o644)
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := OpenNative(dir, nil); err == nil || !strings.Contains(err.Error(), "`upgrade`") {
		t.Fatalf("expected an error that names `upgrade`, got %v", err)
	}
	index, err := UpgradeNative(dir, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer index.Close()
	found, err := index.Search("creme jose", &SearchOptions{NeedExactTotal: true})
	if err != nil || found.TotalHits != 70 {
		t.Fatalf("got %+v, %v", found, err)
	}
}

func TestNativeStatsWriterHealth(t *testing.T) {
	idxDir := filepath.Join(t.TempDir(), "health")
	writer, err := OpenOrCreateNative(idxDir, nil)
	if err != nil {
		t.Fatalf("OpenOrCreateNative failed: %v", err)
	}
	defer writer.Close()

	reader, err := OpenReadOnlyLive(idxDir, nil)
	if err != nil {
		t.Fatalf("OpenReadOnlyLive failed: %v", err)
	}
	defer reader.Close()

	before, err := reader.Stats()
	if err != nil {
		t.Fatalf("Stats before failed: %v", err)
	}
	if before.WriterHealth != nil {
		t.Fatalf("expected nil WriterHealth when unset, got %+v", before.WriterHealth)
	}

	shmPath := filepath.Join(idxDir, "state.shm")
	f, err := os.OpenFile(shmPath, os.O_RDWR, 0)
	if err != nil {
		t.Fatalf("open state.shm: %v", err)
	}
	buf := make([]byte, 40)
	binary.LittleEndian.PutUint64(buf[0:8], 1)                  // ready
	binary.LittleEndian.PutUint64(buf[8:16], 1700000005000)     // heartbeat_ms
	binary.LittleEndian.PutUint64(buf[16:24], 1700000004000)    // last_sync_ms
	binary.LittleEndian.PutUint64(buf[24:32], 9007199254741523) // source_lsn (> 2^53 - 1)
	binary.LittleEndian.PutUint64(buf[32:40], 2)                // even health_seq
	if _, err := f.WriteAt(buf, 24); err != nil {
		f.Close()
		t.Fatalf("write state.shm: %v", err)
	}
	if err := f.Close(); err != nil {
		t.Fatalf("close state.shm: %v", err)
	}

	after, err := reader.Stats()
	if err != nil {
		t.Fatalf("Stats after failed: %v", err)
	}
	want := &WriterHealth{
		State:       "ready",
		HeartbeatMs: 1700000005000,
		LastSyncMs:  1700000004000,
		SourceLSN:   9007199254741523,
	}
	if !reflect.DeepEqual(after.WriterHealth, want) {
		t.Fatalf("got WriterHealth %+v, want %+v", after.WriterHealth, want)
	}
}
