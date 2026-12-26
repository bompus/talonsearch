//go:build cgo

package talonsearch

/*
#cgo linux LDFLAGS: -ldl

#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
static void* talon_dlopen(const char* path) { return (void*)LoadLibraryA(path); }
static void* talon_dlsym(void* h, const char* sym) { return (void*)GetProcAddress((HMODULE)h, sym); }
static char* talon_strdup(const char* s) { return s ? _strdup(s) : NULL; }
#else
#include <dlfcn.h>
static void* talon_dlopen(const char* path) { return dlopen(path, RTLD_NOW | RTLD_LOCAL); }
static void* talon_dlsym(void* h, const char* sym) { return dlsym(h, sym); }
static char* talon_strdup(const char* s) { return s ? strdup(s) : NULL; }
#endif

typedef void* (*fn_create_empty)(const char*, const char*);
typedef void* (*fn_open_or_create)(const char*, const char*);
typedef void* (*fn_build_and_open)(const char*, const char*, const char*, uint32_t);
typedef void* (*fn_open)(const char*);
typedef void* (*fn_open_ro_live)(const char*);
typedef uint32_t (*fn_search_fast)(
	void*, const char*, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t,
	const char*, const char*, uint64_t*, float*, uint64_t*);
typedef char* (*fn_exec_json)(void*, const char*);
typedef char* (*fn_exec_json_several)(void* const*, uint32_t, const char*);
typedef uint64_t* (*fn_search_ids)(void*, const char*, uint64_t*);
typedef void (*fn_free_ids)(uint64_t*, uint64_t);
typedef void (*fn_free_str)(char*);
typedef void (*fn_close)(void*);
typedef const char* (*fn_last_error)(void);

typedef struct {
	void* dl;
	fn_create_empty create_empty;
	fn_open_or_create open_or_create;
	fn_build_and_open build_and_open;
	fn_open open;
	fn_open upgrade;
	fn_open_ro_live open_ro_live;
	fn_search_fast search_fast;
	fn_exec_json exec_json;
	fn_exec_json_several exec_json_several;
	fn_search_ids search_ids;
	fn_free_ids free_ids;
	fn_free_str free_str;
	fn_close close;
	fn_last_error last_error;
} talon_api_t;

static int talon_load_api(const char* path, talon_api_t* out) {
	void* dl = talon_dlopen(path);
	if (!dl) return -1;
	out->dl = dl;
	out->create_empty = (fn_create_empty)talon_dlsym(dl, "talon_create_empty");
	out->open_or_create = (fn_open_or_create)talon_dlsym(dl, "talon_open_or_create");
	out->build_and_open = (fn_build_and_open)talon_dlsym(dl, "talon_build_and_open");
	out->open = (fn_open)talon_dlsym(dl, "talon_open");
	out->upgrade = (fn_open)talon_dlsym(dl, "talon_upgrade");
	out->open_ro_live = (fn_open_ro_live)talon_dlsym(dl, "talon_open_read_only_live");
	out->search_fast = (fn_search_fast)talon_dlsym(dl, "talon_search_fast");
	out->exec_json = (fn_exec_json)talon_dlsym(dl, "talon_exec_json");
	out->exec_json_several = (fn_exec_json_several)talon_dlsym(dl, "talon_exec_json_several");
	out->search_ids = (fn_search_ids)talon_dlsym(dl, "talon_search_ids");
	out->free_ids = (fn_free_ids)talon_dlsym(dl, "talon_free_ids");
	out->free_str = (fn_free_str)talon_dlsym(dl, "talon_free_str");
	out->close = (fn_close)talon_dlsym(dl, "talon_close");
	out->last_error = (fn_last_error)talon_dlsym(dl, "talon_last_error");
	if (!out->create_empty || !out->open_or_create || !out->build_and_open ||
		!out->open || !out->upgrade || !out->open_ro_live || !out->search_fast ||
		!out->exec_json_several || !out->search_ids || !out->free_ids || !out->exec_json || !out->free_str || !out->close || !out->last_error) {
		return -2;
	}
	return 0;
}

// Duplicate TLS error string while still on the same OS thread so goroutine migration cannot UAF.
static void* call_create_empty(talon_api_t* api, const char* dir, const char* schema, char** err_out) {
	void* h = api->create_empty(dir, schema);
	if (!h && err_out) *err_out = talon_strdup(api->last_error());
	return h;
}
static void* call_open_or_create(talon_api_t* api, const char* dir, const char* schema, char** err_out) {
	void* h = api->open_or_create(dir, schema);
	if (!h && err_out) *err_out = talon_strdup(api->last_error());
	return h;
}
static void* call_build_and_open(talon_api_t* api, const char* jsonl, const char* dir, const char* schema, uint32_t threads, char** err_out) {
	void* h = api->build_and_open(jsonl, dir, schema, threads);
	if (!h && err_out) *err_out = talon_strdup(api->last_error());
	return h;
}
static void* call_open(talon_api_t* api, const char* dir, char** err_out) {
	void* h = api->open(dir);
	if (!h && err_out) *err_out = talon_strdup(api->last_error());
	return h;
}
static void* call_upgrade(talon_api_t* api, const char* dir, char** err_out) {
	void* h = api->upgrade(dir);
	if (!h && err_out) *err_out = talon_strdup(api->last_error());
	return h;
}
static void* call_open_ro_live(talon_api_t* api, const char* dir, char** err_out) {
	void* h = api->open_ro_live(dir);
	if (!h && err_out) *err_out = talon_strdup(api->last_error());
	return h;
}
static uint32_t call_search_fast(
	talon_api_t* api, void* h, const char* q, uint32_t lim, uint32_t flags,
	uint32_t tenant, uint32_t ymin, uint32_t ymax, const char* st, const char* cat,
	uint64_t* out_ids, float* out_scores, uint64_t* out_total, char** err_out) {
	uint32_t n = api->search_fast(h, q, lim, flags, tenant, ymin, ymax, st, cat, out_ids, out_scores, out_total);
	if (n == 0 && err_out) {
		const char* e = api->last_error();
		if (e && e[0] != '\0') *err_out = talon_strdup(e);
	}
	return n;
}
static char* call_exec_json(talon_api_t* api, void* h, const char* cmd) {
	return api->exec_json(h, cmd);
}
static char* call_exec_json_several(talon_api_t* api, void* const* handles, uint32_t count, const char* cmd) {
	return api->exec_json_several(handles, count, cmd);
}
static uint64_t* call_search_ids(talon_api_t* api, void* h, const char* request, uint64_t* out_len, char** err_out) {
	uint64_t* ids = api->search_ids(h, request, out_len);
	if (!ids) *err_out = talon_strdup(api->last_error());
	return ids;
}
static void call_free_ids(talon_api_t* api, uint64_t* ids, uint64_t len) {
	api->free_ids(ids, len);
}
static void call_free_str(talon_api_t* api, char* ptr) {
	api->free_str(ptr);
}
static void call_close(talon_api_t* api, void* h) {
	api->close(h);
}
*/
import "C"

import (
	"cmp"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"sync"
	"unsafe"
)

const (
	fastMaxLimit   = 256
	flagExactTotal = 1
	flagProximity  = 2
	flagHasTenant  = 4
	flagHasYearMin = 8
	flagHasYearMax = 16
)

// fastSorts holds each order in the bits above the flags.
var fastSorts = map[string]uint32{
	"": 0, "relevance": 0, "id_asc": 32, "id_desc": 64, "year_desc": 96, "year_asc": 128,
}

var (
	libMu      sync.Mutex
	loadedLibs = map[string]*C.talon_api_t{}
)

// NativeOptions configures loading libtalonsearch_ffi and optional schema/threads.
type NativeOptions struct {
	LibPath string
	Schema  *Schema
	Threads int
	// Takes the place of Schema: that of a talonsearch.json, as it is written.
	schemaJSON json.RawMessage
}

type fastScratch struct {
	ids    [fastMaxLimit]uint64
	scores [fastMaxLimit]float32
}

var fastScratchPool = sync.Pool{
	New: func() any { return new(fastScratch) },
}

// TalonNativeIndex is an in-process or zero-IPC shared-memory (`OpenReadOnlyLive`) TalonSearch handle
// dynamically loaded from `libtalonsearch_ffi` with zero link-time or third-party Go dependencies.
// Safe for concurrent multi-goroutine reads via RWMutex + pooled scratch buffers.
type TalonNativeIndex struct {
	mu        sync.RWMutex
	api       *C.talon_api_t
	handle    unsafe.Pointer
	stringIDs bool
}

type ffiResponse struct {
	OK           bool            `json:"ok"`
	Search       *SearchResponse `json:"search"`
	Completions  []string        `json:"completions"`
	Missing      []any           `json:"missing"`
	SyncID       string          `json:"sync_id"`
	Sync         *SyncReport     `json:"sync"`
	Doc          json.RawMessage `json:"doc"`
	Docs         []*Doc          `json:"docs"`
	Schema       Schema          `json:"schema"`
	Meta         *SegmentMeta    `json:"meta"`
	Documents    int             `json:"documents"`
	L0Docs       int             `json:"l0_docs"`
	SegmentCount int             `json:"segment_count"`
	Count        int             `json:"count"`
	Error        string          `json:"error"`
}

func resolveLibPath(explicit string) (string, error) {
	if explicit != "" {
		return explicit, nil
	}
	if env := os.Getenv("TALONSEARCH_LIB_PATH"); env != "" {
		if _, err := os.Stat(env); err != nil {
			return "", fmt.Errorf("TALONSEARCH_LIB_PATH names a file that cannot be used: %w", err)
		}
		return env, nil
	}
	name := "libtalonsearch_ffi.so"
	switch runtime.GOOS {
	case "darwin":
		name = "libtalonsearch_ffi.dylib"
	case "windows":
		name = "talonsearch_ffi.dll"
	}
	candidates := []string{}
	if _, srcFile, _, ok := runtime.Caller(0); ok {
		repoRoot := filepath.Dir(filepath.Dir(filepath.Dir(srcFile)))
		candidates = append(
			candidates,
			filepath.Join(repoRoot, "target", "release", name),
			filepath.Join(repoRoot, "target", "debug", name),
		)
	}
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		candidates = append(
			candidates,
			filepath.Join(home, ".local", "share", "talonsearch", "current", "lib", name),
			filepath.Join(home, ".local", "lib", name),
		)
	}
	candidates = append(
		candidates,
		filepath.Join("/usr/local/lib", name),
		filepath.Join("/usr/lib", name),
	)
	for _, p := range candidates {
		if _, err := os.Stat(p); err == nil {
			if abs, err := filepath.Abs(p); err == nil {
				return abs, nil
			}
			return p, nil
		}
	}
	return name, nil
}

func loadNativeAPI(explicitPath string) (*C.talon_api_t, error) {
	resolved, err := resolveLibPath(explicitPath)
	if err != nil {
		return nil, err
	}
	libMu.Lock()
	defer libMu.Unlock()
	if api, ok := loadedLibs[resolved]; ok {
		return api, nil
	}
	api := (*C.talon_api_t)(C.calloc(1, C.size_t(unsafe.Sizeof(C.talon_api_t{}))))
	if api == nil {
		return nil, errors.New("out of memory allocating talon_api_t")
	}
	cPath := C.CString(resolved)
	defer C.free(unsafe.Pointer(cPath))
	rc := C.talon_load_api(cPath, api)
	if rc != 0 {
		C.free(unsafe.Pointer(api))
		return nil, fmt.Errorf("failed to load %q (code=%d); to install it, see https://github.com/bompus/talonsearch/blob/main/docs/install.md, or name it in TALONSEARCH_LIB_PATH or NativeOptions.LibPath", resolved, int(rc))
	}
	loadedLibs[resolved] = api
	return api, nil
}

func marshalOptionalSchema(opts NativeOptions) (*C.char, error) {
	if opts.schemaJSON != nil {
		return C.CString(string(opts.schemaJSON)), nil
	}
	if opts.Schema == nil {
		return nil, nil
	}
	raw, err := json.Marshal(opts.Schema)
	if err != nil {
		return nil, err
	}
	return C.CString(string(raw)), nil
}

func wrapNativeHandle(api *C.talon_api_t, h unsafe.Pointer, errPtr *C.char, op string) (*TalonNativeIndex, error) {
	if errPtr != nil {
		defer C.free(unsafe.Pointer(errPtr))
	}
	if h == nil {
		msg := "unknown native error"
		if errPtr != nil {
			msg = C.GoString(errPtr)
		}
		return nil, fmt.Errorf("talonsearch.%s failed: %s", op, msg)
	}
	idx := &TalonNativeIndex{api: api, handle: h}
	stats, err := idx.Stats()
	if err != nil {
		idx.Close()
		return nil, err
	}
	// The binary fast path returns integer IDs, so string-ID indexes always use JSON.
	idx.stringIDs = stats.Schema.IDType == "string"
	return idx, nil
}

// openNative loads the library and wraps the handle that `open` returns. `open` gets C strings that
// last until it returns, with a nil schema when `opts` has none.
func openNative(
	op, indexDir string, opts NativeOptions,
	open func(api *C.talon_api_t, dir, schema *C.char, errOut **C.char) unsafe.Pointer,
) (*TalonNativeIndex, error) {
	api, err := loadNativeAPI(opts.LibPath)
	if err != nil {
		return nil, err
	}
	cDir := C.CString(indexDir)
	defer C.free(unsafe.Pointer(cDir))
	cSchema, err := marshalOptionalSchema(opts)
	if err != nil {
		return nil, err
	}
	if cSchema != nil {
		defer C.free(unsafe.Pointer(cSchema))
	}
	var cErr *C.char
	h := open(api, cDir, cSchema, &cErr)
	return wrapNativeHandle(api, h, cErr, op)
}

func orDefaults(opts *NativeOptions) NativeOptions {
	if opts == nil {
		return NativeOptions{}
	}
	return *opts
}

func CreateEmptyNative(indexDir string, opts *NativeOptions) (*TalonNativeIndex, error) {
	return openNative("CreateEmptyNative", indexDir, orDefaults(opts),
		func(api *C.talon_api_t, dir, schema *C.char, errOut **C.char) unsafe.Pointer {
			return C.call_create_empty(api, dir, schema, errOut)
		})
}

func OpenOrCreateNative(indexDir string, opts *NativeOptions) (*TalonNativeIndex, error) {
	return openNative("OpenOrCreateNative", indexDir, orDefaults(opts),
		func(api *C.talon_api_t, dir, schema *C.char, errOut **C.char) unsafe.Pointer {
			return C.call_open_or_create(api, dir, schema, errOut)
		})
}

func BuildAndOpenNative(jsonlPath, indexDir string, opts *NativeOptions) (*TalonNativeIndex, error) {
	o := orDefaults(opts)
	return openNative("BuildAndOpenNative", indexDir, o,
		func(api *C.talon_api_t, dir, schema *C.char, errOut **C.char) unsafe.Pointer {
			cJsonl := C.CString(jsonlPath)
			defer C.free(unsafe.Pointer(cJsonl))
			return C.call_build_and_open(api, cJsonl, dir, schema, C.uint32_t(max(o.Threads, 0)), errOut)
		})
}

// OpenNative opens an existing index, which has its own schema, so the one in `opts` is not read.
func OpenNative(indexDir string, opts *NativeOptions) (*TalonNativeIndex, error) {
	return openNative("OpenNative", indexDir, NativeOptions{LibPath: orDefaults(opts).LibPath},
		func(api *C.talon_api_t, dir, _ *C.char, errOut **C.char) unsafe.Pointer {
			return C.call_open(api, dir, errOut)
		})
}

// UpgradeNative opens an index that an earlier version of TalonSearch may have made. It is built again from
// its own texts then, which takes about as long as adding its documents. Until it is whole, the old one stays
// as it is.
func UpgradeNative(indexDir string, opts *NativeOptions) (*TalonNativeIndex, error) {
	return openNative("UpgradeNative", indexDir, NativeOptions{LibPath: orDefaults(opts).LibPath},
		func(api *C.talon_api_t, dir, _ *C.char, errOut **C.char) unsafe.Pointer {
			return C.call_upgrade(api, dir, errOut)
		})
}

// OpenReadOnlyLive opens a zero-IPC read-only handle synced live via `state.shm`.
func OpenReadOnlyLive(indexDir string, opts *NativeOptions) (*TalonNativeIndex, error) {
	return openNative("OpenReadOnlyLive", indexDir, NativeOptions{LibPath: orDefaults(opts).LibPath},
		func(api *C.talon_api_t, dir, _ *C.char, errOut **C.char) unsafe.Pointer {
			return C.call_open_ro_live(api, dir, errOut)
		})
}

// Close releases the native handle (safe to call multiple times).
func (idx *TalonNativeIndex) Close() {
	idx.mu.Lock()
	defer idx.mu.Unlock()
	if idx.handle != nil {
		C.call_close(idx.api, idx.handle)
		idx.handle = nil
	}
}

func (idx *TalonNativeIndex) Search(query string, opts *SearchOptions) (*SearchResponse, error) {
	var o SearchOptions
	if opts != nil {
		o = *opts
	}
	lim := o.Limit
	if lim <= 0 {
		lim = 20
	}
	off := o.Offset
	if off < 0 {
		off = 0
	}
	prox := true
	if o.EnableProximityBoost != nil {
		prox = *o.EnableProximityBoost
	}

	if strings.IndexByte(query, 0) >= 0 {
		return nil, errors.New("query must not contain NUL bytes")
	}
	hasExtendedFilter := o.Filter != nil && (strings.IndexByte(o.Filter.Status, 0) >= 0 || strings.IndexByte(o.Filter.Category, 0) >= 0 || o.Filter.TenantIDs != nil || o.Filter.Statuses != nil || o.Filter.ExcludeStatuses != nil || o.Filter.Categories != nil || o.Filter.ExcludeCategories != nil || len(o.Filter.Fields) > 0)
	sort, canSort := fastSorts[o.SortBy]
	hasExtendedOpts := o.Explain || o.Profile || o.CorrectTypos || o.SuggestSpelling || o.StrictSyntax || o.FieldWeights != nil || !canSort || len(o.ExcludeTerms) > 0 || o.HighlightPre != "" || o.HighlightPost != "" || o.SnippetChars > 0 || hasExtendedFilter || idx.stringIDs
	if lim <= fastMaxLimit && off == 0 && !o.NeedFacets && !o.Highlight && !o.IncludeDocs && !hasExtendedOpts {
		idx.mu.RLock()
		defer idx.mu.RUnlock()
		if idx.handle == nil {
			return nil, errors.New("TalonNativeIndex has been closed")
		}
		flags := sort
		if o.NeedExactTotal {
			flags |= flagExactTotal
		}
		if prox {
			flags |= flagProximity
		}
		var tenant, ymin, ymax uint32
		var cStatus, cCat *C.char
		if o.Filter != nil {
			if o.Filter.TenantID != nil {
				flags |= flagHasTenant
				tenant = *o.Filter.TenantID
			}
			if o.Filter.YearMin != nil {
				flags |= flagHasYearMin
				ymin = *o.Filter.YearMin
			}
			if o.Filter.YearMax != nil {
				flags |= flagHasYearMax
				ymax = *o.Filter.YearMax
			}
			if o.Filter.Status != "" {
				cStatus = C.CString(o.Filter.Status)
				defer C.free(unsafe.Pointer(cStatus))
			}
			if o.Filter.Category != "" {
				cCat = C.CString(o.Filter.Category)
				defer C.free(unsafe.Pointer(cCat))
			}
		}
		cQ := C.CString(query)
		defer C.free(unsafe.Pointer(cQ))
		buf := fastScratchPool.Get().(*fastScratch)
		defer fastScratchPool.Put(buf)
		var total C.uint64_t
		var cErr *C.char
		n := int(C.call_search_fast(
			idx.api,
			idx.handle,
			cQ,
			C.uint32_t(lim),
			C.uint32_t(flags),
			C.uint32_t(tenant),
			C.uint32_t(ymin),
			C.uint32_t(ymax),
			cStatus,
			cCat,
			(*C.uint64_t)(unsafe.Pointer(&buf.ids[0])),
			(*C.float)(unsafe.Pointer(&buf.scores[0])),
			&total,
			&cErr,
		))
		if cErr != nil {
			msg := C.GoString(cErr)
			C.free(unsafe.Pointer(cErr))
			return nil, fmt.Errorf("talon_search_fast failed: %s", msg)
		}
		hits := make([]SearchHit, n)
		for i := 0; i < n; i++ {
			hits[i] = SearchHit{ID: buf.ids[i], Score: buf.scores[i]}
		}
		return &SearchResponse{Hits: hits, TotalHits: uint64(total)}, nil
	}

	cmd := map[string]any{
		"op":                     "search_parsed",
		"q":                      query,
		"limit":                  lim,
		"offset":                 off,
		"need_exact_total":       o.NeedExactTotal,
		"need_facets":            o.NeedFacets,
		"enable_proximity_boost": prox,
		"highlight":              o.Highlight,
		"include_docs":           o.IncludeDocs,
		"explain":                o.Explain,
		"profile":                o.Profile,
		"correct_typos":          o.CorrectTypos,
		"suggest_spelling":       o.SuggestSpelling,
		"strict_syntax":          o.StrictSyntax,
	}
	if o.Filter != nil {
		cmd["filter"] = o.Filter
	}
	if len(o.ExcludeTerms) > 0 {
		cmd["exclude_terms"] = o.ExcludeTerms
	}
	if o.FieldWeights != nil {
		cmd["field_weights"] = o.FieldWeights
	}
	if o.SortBy != "" {
		cmd["sort_by"] = o.SortBy
	}
	if o.HighlightPre != "" {
		cmd["highlight_pre"] = o.HighlightPre
	}
	if o.HighlightPost != "" {
		cmd["highlight_post"] = o.HighlightPost
	}
	if o.SnippetChars > 0 {
		cmd["snippet_chars"] = o.SnippetChars
	}
	resp, err := idx.execJSON(cmd)
	if err != nil {
		return nil, err
	}
	return resp.Search, nil
}

// SearchStructured executes a structured `SearchRequest` object (`{"query": {"kind": ...}, ...}`).
// The kind "combined" puts queries of any kind together, in its lists "all", "any", "none" and "prefer".
func (idx *TalonNativeIndex) SearchStructured(request map[string]any) (*SearchResponse, error) {
	resp, err := idx.execJSON(map[string]any{"op": "search", "request": request})
	if err != nil {
		return nil, err
	}
	return resp.Search, nil
}

func (idx *TalonNativeIndex) MultiSearch(items []MultiSearchItem) (*MultiSearchResponse, error) {
	results := make([]SearchResponse, len(items))
	for i, it := range items {
		opts := it.SearchOptions
		r, err := idx.Search(it.Q, &opts)
		if err != nil {
			return nil, err
		}
		results[i] = *r
	}
	return &MultiSearchResponse{Results: results}, nil
}

// SearchIDs finds the IDs of all documents that a search matches, for a database that filters, sorts and
// pages them itself.
func (idx *TalonNativeIndex) SearchIDs(query string, opts *IDsOptions) (*MatchingIDs, error) {
	req, err := newIDsRequest(query, opts)
	if err != nil {
		return nil, err
	}
	raw, err := json.Marshal(req)
	if err != nil {
		return nil, err
	}
	idx.mu.RLock()
	defer idx.mu.RUnlock()
	if idx.handle == nil {
		return nil, errors.New("TalonNativeIndex has been closed")
	}
	cReq := C.CString(string(raw))
	defer C.free(unsafe.Pointer(cReq))
	var words C.uint64_t
	var errPtr *C.char
	found := C.call_search_ids(idx.api, idx.handle, cReq, &words, &errPtr)
	if found == nil {
		defer C.free(unsafe.Pointer(errPtr))
		return nil, fmt.Errorf("talon_search_ids failed: %s", C.GoString(errPtr))
	}
	defer C.call_free_ids(idx.api, found, words)
	return readIDs(unsafe.Slice((*byte)(unsafe.Pointer(found)), int(words)*8))
}

// Complete completes the last word of a search while someone types it: "annual le" to
// "annual leave". It returns whole searches, the best first.
func (idx *TalonNativeIndex) Complete(query string, opts *CompleteOptions) ([]string, error) {
	resp, err := idx.execJSON(newCompleteRequest("complete", query, opts))
	if err != nil {
		return nil, err
	}
	return resp.Completions, nil
}

// SearchIndexesNative searches several open indexes as if they were one, for example one for each year.
// Each hit names its Index. A filter holds in all of them.
func SearchIndexesNative(indexes []NamedIndex, query string, opts *SearchOptions) (*SearchResponse, error) {
	req := newSeveralSearch(namesOf(indexes), query, opts)
	req.Op = "search"
	return searchSeveralNative(indexes, req)
}

// SearchIndexesStructuredNative is SearchIndexesNative for a structured `SearchRequest`, as in SearchStructured.
func SearchIndexesStructuredNative(indexes []NamedIndex, request map[string]any) (*SearchResponse, error) {
	req := severalStructured(namesOf(indexes), request)
	req["op"] = "search"
	return searchSeveralNative(indexes, req)
}

func searchSeveralNative(indexes []NamedIndex, request any) (*SearchResponse, error) {
	resp, err := execSeveral(indexes, request)
	if err != nil {
		return nil, err
	}
	return resp.Search, nil
}

// CompleteIndexesNative completes the last word of a search from several open indexes. See Complete.
func CompleteIndexesNative(indexes []NamedIndex, query string, opts *CompleteOptions) ([]string, error) {
	resp, err := execSeveral(indexes, severalCompletion{namesOf(indexes), newCompleteRequest("complete", query, opts)})
	if err != nil {
		return nil, err
	}
	return resp.Completions, nil
}

func namesOf(indexes []NamedIndex) []string {
	names := make([]string, len(indexes))
	for i, index := range indexes {
		names[i] = index.Name
	}
	return names
}

func execSeveral(indexes []NamedIndex, cmd any) (*ffiResponse, error) {
	if len(indexes) == 0 {
		return nil, errors.New("a search takes 1 to 64 indexes; this one names 0")
	}
	rawCmd, err := json.Marshal(cmd)
	if err != nil {
		return nil, err
	}
	toLock := make([]*TalonNativeIndex, len(indexes))
	for i, index := range indexes {
		if index.Index == nil {
			return nil, fmt.Errorf("index '%s' is nil", index.Name)
		}
		toLock[i] = index.Index
	}
	// Each once and always in the same order, so that this never waits for a Close that waits for it.
	address := func(idx *TalonNativeIndex) uintptr { return uintptr(unsafe.Pointer(idx)) }
	slices.SortFunc(toLock, func(a, b *TalonNativeIndex) int { return cmp.Compare(address(a), address(b)) })
	for _, idx := range slices.Compact(toLock) {
		idx.mu.RLock()
		defer idx.mu.RUnlock()
	}
	api := indexes[0].Index.api
	handles := make([]unsafe.Pointer, len(indexes))
	for i, index := range indexes {
		if handles[i] = index.Index.handle; handles[i] == nil {
			return nil, fmt.Errorf("index '%s' has been closed", index.Name)
		}
		if index.Index.api != api {
			return nil, fmt.Errorf("index '%s' was opened with another native library", index.Name)
		}
	}
	cCmd := C.CString(string(rawCmd))
	defer C.free(unsafe.Pointer(cCmd))
	return takeAnswer(api, C.call_exec_json_several(api, &handles[0], C.uint32_t(len(handles)), cCmd))
}

// Upsert adds or replaces documents: one struct or map, or a slice of them. It returns how many
// were written. Large slices are written in batches, so an error partway leaves earlier batches written.
func (idx *TalonNativeIndex) Upsert(docs any) (int, error) {
	total := 0
	err := eachBatch(docs, func(batch json.RawMessage) error {
		resp, err := idx.execJSON(map[string]any{"op": "upsert", "docs": batch})
		if err == nil {
			total += resp.Count
		}
		return err
	})
	return total, err
}

// Update changes only the given fields of one document. It reports false when the document does
// not exist. changes is a map or a struct whose unset fields are omitted from its JSON.
func (idx *TalonNativeIndex) Update(id, changes any) (bool, error) {
	if _, err := idList([]any{id}); err != nil {
		return false, err
	}
	resp, err := idx.execJSON(map[string]any{"op": "update", "id": id, "changes": changes})
	return err == nil && resp.Count > 0, err
}

// UpdateMany changes only the fields present in each document. Every document carries its ID.
func (idx *TalonNativeIndex) UpdateMany(docs any) (*UpdateReport, error) {
	total := &UpdateReport{}
	err := eachBatch(docs, func(batch json.RawMessage) error {
		resp, err := idx.execJSON(map[string]any{"op": "update", "docs": batch})
		if err == nil {
			total.Count += resp.Count
			total.Missing = append(total.Missing, resp.Missing...)
		}
		return err
	})
	return total, err
}

// Sync makes the index match docs exactly: it writes what changed and deletes what is missing.
// Nothing is deleted unless every document arrives, and an empty input is refused unless
// AllowEmpty. Use BeginSync to stream documents from a cursor.
func (idx *TalonNativeIndex) Sync(docs any, opts *SyncOptions) (*SyncReport, error) {
	if opts == nil {
		opts = &SyncOptions{}
	}
	s, err := idx.BeginSync(opts.Filter)
	if err != nil {
		return nil, err
	}
	if err := s.Put(docs); err != nil {
		_ = s.Abort()
		return nil, err
	}
	report, err := s.Commit(opts.AllowEmpty)
	if err != nil {
		_ = s.Abort()
	}
	return report, err
}

// NativeSyncSession is an open sync: call Put as often as needed, then Commit.
type NativeSyncSession struct {
	idx *TalonNativeIndex
	id  string
}

// BeginSync starts a sync. filter, when set, limits which documents may be deleted.
func (idx *TalonNativeIndex) BeginSync(filter *FilterSpec) (*NativeSyncSession, error) {
	cmd := map[string]any{"op": "sync_begin"}
	if filter != nil {
		if err := checkSyncFilter(filter); err != nil {
			return nil, err
		}
		cmd["filter"] = filter
	}
	resp, err := idx.execJSON(cmd)
	if err != nil {
		return nil, err
	}
	return &NativeSyncSession{idx: idx, id: resp.SyncID}, nil
}

// Put adds documents to the sync. After an error, send the same documents again or call Abort:
// Commit deletes what it did not receive.
func (s *NativeSyncSession) Put(docs any) error {
	return eachBatch(docs, func(batch json.RawMessage) error {
		_, err := s.idx.execJSON(map[string]any{"op": "sync_put", "sync_id": s.id, "docs": batch})
		return err
	})
}

// Commit deletes the documents that were not sent and closes the sync.
func (s *NativeSyncSession) Commit(allowEmpty bool) (*SyncReport, error) {
	resp, err := s.idx.execJSON(map[string]any{"op": "sync_commit", "sync_id": s.id, "allow_empty": allowEmpty})
	if err != nil {
		return nil, err
	}
	return resp.Sync, nil
}

// Abort closes the sync without deleting anything. Documents already sent stay written.
func (s *NativeSyncSession) Abort() error {
	_, err := s.idx.execJSON(map[string]any{"op": "sync_abort", "sync_id": s.id})
	return err
}

// GetDoc returns (nil, nil) when the document does not exist or has been deleted.
func (idx *TalonNativeIndex) GetDoc(id uint64) (*Doc, error) {
	var out Doc
	found, err := idx.GetInto(id, &out)
	if !found {
		return nil, err
	}
	return &out, nil
}

// GetInto reads a document into your own struct or map. It reports false when there is none.
func (idx *TalonNativeIndex) GetInto(id, out any) (bool, error) {
	if _, err := idList([]any{id}); err != nil {
		return false, err
	}
	resp, err := idx.execJSON(map[string]any{"op": "get_doc", "id": id})
	if err != nil || len(resp.Doc) == 0 {
		return false, err
	}
	err = json.Unmarshal(resp.Doc, out)
	return err == nil, err
}

// GetDocs returns one entry per ID, nil where there is no document.
func (idx *TalonNativeIndex) GetDocs(ids []uint64) ([]*Doc, error) {
	if ids == nil {
		ids = []uint64{}
	}
	resp, err := idx.execJSON(map[string]any{"op": "get_docs", "ids": ids})
	if err != nil {
		return nil, err
	}
	return resp.Docs, nil
}

// Delete removes documents by ID (integers or strings) and ignores IDs that are not stored.
func (idx *TalonNativeIndex) Delete(ids ...any) error {
	list, err := idList(ids)
	if err != nil {
		return err
	}
	_, err = idx.execJSON(map[string]any{"op": "delete", "ids": list})
	return err
}

// Persist returns once every write that finished before the call survives a power loss.
func (idx *TalonNativeIndex) Persist() error {
	_, err := idx.execJSON(map[string]any{"op": "persist"})
	return err
}

func (idx *TalonNativeIndex) Flush(threads int) (*SegmentMeta, error) {
	return idx.writeSegment(map[string]any{"op": "flush_l0"}, threads)
}

func (idx *TalonNativeIndex) Compact(threads int) (*SegmentMeta, error) {
	return idx.writeSegment(map[string]any{"op": "compact"}, threads)
}

// writeSegment runs a command that writes a segment. Without a positive `threads`, the engine chooses.
func (idx *TalonNativeIndex) writeSegment(cmd map[string]any, threads int) (*SegmentMeta, error) {
	if threads > 0 {
		cmd["threads"] = threads
	}
	resp, err := idx.execJSON(cmd)
	if err != nil {
		return nil, err
	}
	return resp.Meta, nil
}

func (idx *TalonNativeIndex) Stats() (*StatsResponse, error) {
	resp, err := idx.execJSON(map[string]any{"op": "stats"})
	if err != nil {
		return nil, err
	}
	var meta SegmentMeta
	if resp.Meta != nil {
		meta = *resp.Meta
	}
	return &StatsResponse{
		OK:           true,
		Schema:       resp.Schema,
		Meta:         meta,
		Documents:    resp.Documents,
		L0Docs:       resp.L0Docs,
		SegmentCount: resp.SegmentCount,
	}, nil
}

func (idx *TalonNativeIndex) execJSON(cmd any) (*ffiResponse, error) {
	rawCmd, err := json.Marshal(cmd)
	if err != nil {
		return nil, err
	}
	idx.mu.RLock()
	defer idx.mu.RUnlock()
	if idx.handle == nil {
		return nil, errors.New("TalonNativeIndex has been closed")
	}
	cCmd := C.CString(string(rawCmd))
	defer C.free(unsafe.Pointer(cCmd))
	return takeAnswer(idx.api, C.call_exec_json(idx.api, idx.handle, cCmd))
}

func takeAnswer(api *C.talon_api_t, cResp *C.char) (*ffiResponse, error) {
	if cResp == nil {
		return nil, errors.New("the native library returned nothing")
	}
	defer C.call_free_str(api, cResp)
	var resp ffiResponse
	if err := json.Unmarshal([]byte(C.GoString(cResp)), &resp); err != nil {
		return nil, err
	}
	if !resp.OK {
		if resp.Error == "" {
			return nil, errors.New("talonsearch native error")
		}
		return nil, errors.New(resp.Error)
	}
	return &resp, nil
}
