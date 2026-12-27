//go:build !cgo

package talonsearch

import (
	"encoding/json"
	"errors"
)

var errNativeRequiresCGO = errors.New(
	"talonsearch.TalonNativeIndex requires CGO_ENABLED=1 (or use NewTalonHttpClient with WithUnixSocket for zero-CGO builds)",
)

// NativeOptions configures loading libtalonsearch_ffi and optional schema/threads.
type NativeOptions struct {
	LibPath string
	Schema  *Schema
	Threads int
	// Takes the place of Schema: that of a talonsearch.json, as it is written.
	schemaJSON json.RawMessage
}

// TalonNativeIndex stub compiled when CGO_ENABLED=0 so pure-Go HTTP/UDS builds require no C toolchain.
type TalonNativeIndex struct{}

func CreateEmptyNative(string, *NativeOptions) (*TalonNativeIndex, error) {
	return nil, errNativeRequiresCGO
}
func OpenOrCreateNative(string, *NativeOptions) (*TalonNativeIndex, error) {
	return nil, errNativeRequiresCGO
}
func BuildAndOpenNative(string, string, *NativeOptions) (*TalonNativeIndex, error) {
	return nil, errNativeRequiresCGO
}
func OpenNative(string, *NativeOptions) (*TalonNativeIndex, error) { return nil, errNativeRequiresCGO }
func UpgradeNative(string, *NativeOptions) (*TalonNativeIndex, error) {
	return nil, errNativeRequiresCGO
}
func OpenReadOnlyLive(string, *NativeOptions) (*TalonNativeIndex, error) {
	return nil, errNativeRequiresCGO
}
func (*TalonNativeIndex) Close() {}
func (*TalonNativeIndex) Search(string, *SearchOptions) (*SearchResponse, error) {
	return nil, errNativeRequiresCGO
}
func (*TalonNativeIndex) SearchStructured(map[string]any) (*SearchResponse, error) {
	return nil, errNativeRequiresCGO
}
func (*TalonNativeIndex) MultiSearch([]MultiSearchItem) (*MultiSearchResponse, error) {
	return nil, errNativeRequiresCGO
}
func (*TalonNativeIndex) Complete(string, *CompleteOptions) ([]string, error) {
	return nil, errNativeRequiresCGO
}
func SearchIndexesNative([]NamedIndex, string, *SearchOptions) (*SearchResponse, error) {
	return nil, errNativeRequiresCGO
}
func SearchIndexesStructuredNative([]NamedIndex, map[string]any) (*SearchResponse, error) {
	return nil, errNativeRequiresCGO
}
func CompleteIndexesNative([]NamedIndex, string, *CompleteOptions) ([]string, error) {
	return nil, errNativeRequiresCGO
}
func (*TalonNativeIndex) SearchIDs(string, *IDsOptions) (*MatchingIDs, error) {
	return nil, errNativeRequiresCGO
}
func (*TalonNativeIndex) Upsert(any) (int, error)       { return 0, errNativeRequiresCGO }
func (*TalonNativeIndex) Update(any, any) (bool, error) { return false, errNativeRequiresCGO }
func (*TalonNativeIndex) UpdateMany(any) (*UpdateReport, error) {
	return nil, errNativeRequiresCGO
}
func (*TalonNativeIndex) Sync(any, *SyncOptions) (*SyncReport, error) {
	return nil, errNativeRequiresCGO
}
func (*TalonNativeIndex) BeginSync(*FilterSpec) (*NativeSyncSession, error) {
	return nil, errNativeRequiresCGO
}

// NativeSyncSession stub compiled when CGO_ENABLED=0.
type NativeSyncSession struct{}

func (*NativeSyncSession) Put(any) error { return errNativeRequiresCGO }
func (*NativeSyncSession) Commit(bool) (*SyncReport, error) {
	return nil, errNativeRequiresCGO
}
func (*NativeSyncSession) Abort() error { return errNativeRequiresCGO }

func (*TalonNativeIndex) GetDoc(uint64) (*Doc, error)       { return nil, errNativeRequiresCGO }
func (*TalonNativeIndex) GetInto(any, any) (bool, error)    { return false, errNativeRequiresCGO }
func (*TalonNativeIndex) GetDocs([]uint64) ([]*Doc, error)  { return nil, errNativeRequiresCGO }
func (*TalonNativeIndex) Delete(...any) error               { return errNativeRequiresCGO }
func (*TalonNativeIndex) Persist() error                    { return errNativeRequiresCGO }
func (*TalonNativeIndex) Flush(int) (*SegmentMeta, error)   { return nil, errNativeRequiresCGO }
func (*TalonNativeIndex) Compact(int) (*SegmentMeta, error) { return nil, errNativeRequiresCGO }
func (*TalonNativeIndex) Stats() (*StatsResponse, error)    { return nil, errNativeRequiresCGO }
