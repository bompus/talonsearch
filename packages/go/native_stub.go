//go:build !cgo

package talonsearch

import "errors"

var errNativeRequiresCGO = errors.New(
	"talonsearch.NativeIndex requires CGO_ENABLED=1 (or use NewClient with WithUnixSocket for zero-CGO builds)",
)

// NativeOptions configures loading libtalonsearch_ffi and optional schema/threads.
type NativeOptions struct {
	LibPath string
	Schema  *Schema
	Threads int
}

// NativeIndex stub compiled when CGO_ENABLED=0 so pure-Go HTTP/UDS builds require no C toolchain.
type NativeIndex struct{}

func CreateEmptyNative(string, *NativeOptions) (*NativeIndex, error) {
	return nil, errNativeRequiresCGO
}
func OpenOrCreateNative(string, *NativeOptions) (*NativeIndex, error) {
	return nil, errNativeRequiresCGO
}
func BuildAndOpenNative(string, string, *NativeOptions) (*NativeIndex, error) {
	return nil, errNativeRequiresCGO
}
func OpenNative(string, *NativeOptions) (*NativeIndex, error)       { return nil, errNativeRequiresCGO }
func OpenReadOnlyLive(string, *NativeOptions) (*NativeIndex, error) { return nil, errNativeRequiresCGO }
func (*NativeIndex) Close()                                         {}
func (*NativeIndex) Search(string, *SearchOptions) (*SearchResponse, error) {
	return nil, errNativeRequiresCGO
}
func (*NativeIndex) SearchStructured(map[string]any) (*SearchResponse, error) {
	return nil, errNativeRequiresCGO
}
func (*NativeIndex) MultiSearch([]MultiSearchItem) (*MultiSearchResponse, error) {
	return nil, errNativeRequiresCGO
}
func (*NativeIndex) Upsert(any) (int, error)       { return 0, errNativeRequiresCGO }
func (*NativeIndex) Update(any, any) (bool, error) { return false, errNativeRequiresCGO }
func (*NativeIndex) UpdateMany(any) (*UpdateReport, error) {
	return nil, errNativeRequiresCGO
}
func (*NativeIndex) Sync(any, *SyncOptions) (*SyncReport, error) {
	return nil, errNativeRequiresCGO
}
func (*NativeIndex) BeginSync(*FilterSpec) (*NativeSyncSession, error) {
	return nil, errNativeRequiresCGO
}

// NativeSyncSession stub compiled when CGO_ENABLED=0.
type NativeSyncSession struct{}

func (*NativeSyncSession) Put(any) error { return errNativeRequiresCGO }
func (*NativeSyncSession) Commit(bool) (*SyncReport, error) {
	return nil, errNativeRequiresCGO
}
func (*NativeSyncSession) Abort() error { return errNativeRequiresCGO }

func (*NativeIndex) IngestSegment(any, int) (*SegmentMeta, error) {
	return nil, errNativeRequiresCGO
}
func (*NativeIndex) GetDoc(uint64) (*Doc, error)       { return nil, errNativeRequiresCGO }
func (*NativeIndex) GetInto(any, any) (bool, error)    { return false, errNativeRequiresCGO }
func (*NativeIndex) GetDocs([]uint64) ([]*Doc, error)  { return nil, errNativeRequiresCGO }
func (*NativeIndex) Delete(...any) error               { return errNativeRequiresCGO }
func (*NativeIndex) Persist() error                    { return errNativeRequiresCGO }
func (*NativeIndex) Flush(int) (*SegmentMeta, error)   { return nil, errNativeRequiresCGO }
func (*NativeIndex) Compact(int) (*SegmentMeta, error) { return nil, errNativeRequiresCGO }
func (*NativeIndex) Stats() (*StatsResponse, error)    { return nil, errNativeRequiresCGO }
