//go:build cgo

package talonsearch

import (
	"io/fs"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestNativeIndexAndLiveShmSync(t *testing.T) {
	idxDir := filepath.Join(t.TempDir(), "articles")
	writer, err := OpenOrCreateNative(idxDir, &NativeOptions{
		Schema: &Schema{
			Stemmer:  "english",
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

	n, err := writer.Upsert([]Doc{
		{ID: 1, TenantID: 7, Category: "law", Status: "active", Year: 2026, Code: "LAW-001", Title: "Paid Family Leave", Body: "Registered nurses qualify for paid family leave."},
		{ID: 2, TenantID: 7, Category: "form", Status: "active", Year: 2025, Code: "MCQUEEN-02", Title: "Disciplinary Warning Form", Body: "Formal coaching and disciplinary documentation."},
	})
	if err != nil || n != 2 {
		t.Fatalf("Upsert got n=%d err=%v", n, err)
	}

	tenant7 := uint32(7)
	tenant99 := uint32(99)
	fast, err := live.Search("family | leave", &SearchOptions{
		Limit:          10,
		Filter:         &FilterSpec{TenantID: &tenant7, Status: "active"},
		NeedExactTotal: true,
	})
	if err != nil || len(fast.Hits) != 1 || fast.Hits[0].ID != 1 || fast.TotalHits != 1 {
		t.Fatalf("fast Search unexpected: %+v err=%v", fast, err)
	}
	_, err = live.Search(`"`+strings.Repeat("family ", 257)+`"`, nil)
	if err == nil || !strings.Contains(err.Error(), "the most is 256") {
		t.Fatalf("expected a phrase of 257 words to be refused, got %v", err)
	}

	typo, err := live.Search("famliy", &SearchOptions{CorrectTypos: true})
	if err != nil || len(typo.Hits) != 1 || len(typo.Corrected) != 1 || typo.Corrected[0].TakenFor != "family" {
		t.Fatalf("corrected Search unexpected: %+v err=%v", typo, err)
	}
	meant, err := live.Search("famliy", &SearchOptions{SuggestSpelling: true})
	if err != nil || len(meant.Hits) != 0 || meant.DidYouMean != "family" {
		t.Fatalf("suggested spelling unexpected: %+v err=%v", meant, err)
	}

	// Multi-tenant isolation on fast path
	other, err := live.Search("family | leave", &SearchOptions{
		Limit:          10,
		Filter:         &FilterSpec{TenantID: &tenant99, Status: "active"},
		NeedExactTotal: true,
	})
	if err != nil || other.TotalHits != 0 || len(other.Hits) != 0 {
		t.Fatalf("expected 0 hits for tenant 99, got %+v err=%v", other, err)
	}

	// A tenant given in Fields can be nil by mistake, which must not mean every tenant.
	_, err = live.Search("family", &SearchOptions{Filter: &FilterSpec{Fields: map[string]any{"tenant_id": nil}}})
	if err == nil || !strings.Contains(err.Error(), "filter `tenant_id` has no value") {
		t.Fatalf("a nil tenant in Fields must be refused, got %v", err)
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
	if err != nil || len(after.Hits) != 1 || after.Hits[0].ID != 1 || !strings.Contains(after.Hits[0].Snippet, "<mark>") || !strings.Contains(after.Hits[0].HighlightedTitle, "<mark>") || after.Hits[0].Doc == nil || after.Hits[0].Doc.Code != "LAW-001" {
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

func TestSortedSearchesAreTheSameWithoutJSON(t *testing.T) {
	idx, err := OpenOrCreateNative(filepath.Join(t.TempDir(), "sorted"), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer idx.Close()
	var docs []map[string]any
	for i := 1; i < 40; i++ {
		docs = append(docs, map[string]any{"id": i, "title": "alpha", "year": 2000 + i*7%5})
	}
	if _, err := idx.Upsert(docs); err != nil {
		t.Fatal(err)
	}
	for order, first := range map[string]uint64{"id_asc": 1, "id_desc": 39, "year_desc": 2, "year_asc": 5} {
		// Up to 256 hits come without JSON.
		fast, err := idx.Search("alpha", &SearchOptions{SortBy: order, Limit: 256})
		if err != nil {
			t.Fatal(err)
		}
		slow, err := idx.Search("alpha", &SearchOptions{SortBy: order, Limit: 257})
		if err != nil {
			t.Fatal(err)
		}
		if !reflect.DeepEqual(fast, slow) || len(fast.Hits) != 39 || fast.Hits[0].ID != first {
			t.Fatalf("%s: got %+v, want %+v", order, fast, slow)
		}
	}
	if _, err := idx.Search("alpha", &SearchOptions{SortBy: "newest"}); err == nil || !strings.Contains(err.Error(), "unknown variant `newest`") {
		t.Fatalf("unknown order: %v", err)
	}
}

func TestAFilterMeansTheSameWithoutJSON(t *testing.T) {
	num := func(n uint32) *uint32 { return &n }
	filters := []*FilterSpec{
		nil, {}, {TenantID: num(0)}, {TenantID: num(7)}, {TenantIDs: []uint32{}}, {TenantIDs: []uint32{7}},
		{YearMin: num(0)}, {YearMin: num(2024)}, {YearMax: num(2023)}, {Statuses: []string{}}, {Categories: []string{"acme"}},
	}
	for _, s := range []string{" ", "active", "acme", "7", "a\x00b"} {
		filters = append(filters, &FilterSpec{Status: s}, &FilterSpec{Category: s}, &FilterSpec{Status: s, TenantID: num(7)})
	}
	for _, key := range []string{"tenant_id", "status", "category", "year", "year_min", "customer", "account", "kind", "nothing"} {
		for _, v := range []any{nil, "", "active", "7", 7, 1.5, true, []string{"active"}, map[string]any{"min": 2024}} {
			filters = append(filters, &FilterSpec{Fields: map[string]any{key: v}})
		}
	}
	mapped := &FieldMap{Title: Sources{"name"}, TenantID: "account", Category: "customer"}
	for n, fields := range []*FieldMap{{}, mapped} {
		idx, err := OpenOrCreateNative(filepath.Join(t.TempDir(), "filters"), &NativeOptions{Schema: &Schema{Fields: fields}})
		if err != nil {
			t.Fatal(err)
		}
		defer idx.Close()
		own := func(mine, engine string) string {
			if mine == "" {
				return engine
			}
			return mine
		}
		title := "title"
		if len(fields.Title) > 0 {
			title = fields.Title[0]
		}
		for i, row := range [][3]any{{"active", "acme", 7}, {"acme", "active", 8}, {"", "", 0}, {"true", "7", 1}} {
			doc := map[string]any{"id": i, title: "alpha", "year": 2023 + i%2}
			doc["status"] = row[0]
			doc[own(fields.Category, "category")] = row[1]
			doc[own(fields.TenantID, "tenant_id")] = row[2]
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
			for _, order := range []string{"relevance", "id_asc"} {
				fast, fastErr := idx.Search("alpha", &SearchOptions{Filter: f, SortBy: order, Limit: 256})
				slow, slowErr := idx.Search("alpha", &SearchOptions{Filter: f, SortBy: order, Limit: 257})
				if !reflect.DeepEqual(fast, slow) || !reflect.DeepEqual(fastErr, slowErr) {
					t.Errorf("index %d, filter %+v, %s: got %+v %v, want %+v %v", n, f, order, fast, fastErr, slow, slowErr)
				}
			}
		}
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
	raw := `{"data_dir": "data", "indexes": {"products": {"fields": {"title": "name"}, "stored": ["price"], "source": {"url": "$X", "table": "t"}}}}`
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

	// The same folder on a server with copies, whose leader takes the writes.
	raw = `{"cluster": {"secret": "0123456789abcdef", "leader": "http://10.0.0.1:7700"}, ` + raw[1:]
	if err := os.WriteFile(config, []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := OpenFromConfig("products", config); err == nil || !strings.Contains(err.Error(), "write to the leader, http://10.0.0.1:7700, or") {
		t.Fatalf("a copy is opened for writing: %v", err)
	}
	copied, err := OpenReadOnlyFromConfig("products", config)
	if err != nil {
		t.Fatal(err)
	}
	copied.Close()
}

func TestOpenFromConfigDropsNoSetting(t *testing.T) {
	open := func(settings string) (*TalonNativeIndex, error) {
		config := filepath.Join(t.TempDir(), "talonsearch.json")
		if err := os.WriteFile(config, []byte(`{"indexes": {"products": `+settings+`}}`), 0o600); err != nil {
			t.Fatal(err)
		}
		return OpenFromConfig("products", config)
	}
	for _, unknown := range []string{"stemer", "Stemmer"} {
		idx, err := open(`{"` + unknown + `": "none"}`)
		if err == nil {
			idx.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "unknown field `"+unknown+"`") {
			t.Errorf("%s: got %v", unknown, err)
		}
	}
	idx, err := open(`{"weight_body": 0}`)
	if err != nil {
		t.Fatal(err)
	}
	defer idx.Close()
	if stats, err := idx.Stats(); err != nil || stats.Schema.WeightBody != 0 {
		t.Errorf("got %+v err=%v", stats, err)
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

func TestUpgradeOfAnEarlierVersion(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "old")
	from := filepath.FromSlash("../../crates/talonsearch-core/tests/formats/1/index")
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
