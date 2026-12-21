package talonsearch

import (
	"bufio"
	"context"
	"errors"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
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
	port := 19300 + (os.Getpid() % 600)
	args := []string{"--data-dir", dataDir, "--http", "127.0.0.1:" + strconv.Itoa(port)}
	var unixSock string
	if runtime.GOOS != "windows" {
		unixSock = filepath.Join(tmpDir, "http.sock")
		args = append(args, "--http-unix", unixSock)
	}

	cmd := exec.Command(daemonBin, args...)
	stdout, err := cmd.StdoutPipe()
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

	readyCh := make(chan bool, 1)
	go func() {
		sc := bufio.NewScanner(stdout)
		for sc.Scan() {
			if strings.Contains(sc.Text(), "READY") {
				readyCh <- true
				return
			}
		}
		readyCh <- false
	}()
	select {
	case ok := <-readyCh:
		if !ok {
			t.Fatal("talonsearchd exited before READY")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("talonsearchd startup timeout")
	}

	ctx := context.Background()
	tcp := NewClient("http://127.0.0.1:" + strconv.Itoa(port))
	defer tcp.Close()
	uds := tcp
	if unixSock != "" {
		uds = NewClient("", WithUnixSocket(unixSock))
		defer uds.Close()
	}

	health, err := tcp.Health(ctx)
	if err != nil || !health.OK {
		t.Fatalf("Health failed: %v %+v", err, health)
	}

	minInfix := uint8(2)
	if _, err := tcp.CreateIndex(ctx, "articles", &CreateIndexOptions{
		Schema: &Schema{
			Stemmer:     "english",
			MinInfixLen: &minInfix,
			Synonyms:    [][]string{{"writeup", "disciplinary"}},
		},
	}); err != nil {
		t.Fatalf("CreateIndex failed: %v", err)
	}

	indexes, err := tcp.ListIndexes(ctx)
	if err != nil || len(indexes) != 1 || indexes[0] != "articles" {
		t.Fatalf("ListIndexes got %v, err=%v", indexes, err)
	}

	n, err := tcp.Upsert(ctx, "articles", []Doc{
		{ID: 1, TenantID: 7, Category: "law", Status: "active", Year: 2026, Code: "LAW-001", Title: "Paid Family Leave", Body: "Registered nurses qualify for paid family leave."},
		{ID: 2, TenantID: 7, Category: "form", Status: "active", Year: 2025, Code: "MCQUEEN-02", Title: "Disciplinary Warning Form", Body: "Formal coaching and disciplinary documentation."},
	})
	if err != nil || n != 2 {
		t.Fatalf("Upsert got n=%d err=%v", n, err)
	}

	tenant7 := uint32(7)
	res, err := uds.Search(ctx, "articles", "writeup", &SearchOptions{
		Filter:        &FilterSpec{TenantID: &tenant7, Status: "active"},
		HighlightBody: true,
		IncludeDocs:   true,
	})
	if err != nil || len(res.Hits) != 1 || res.Hits[0].ID != 2 || res.Hits[0].Doc == nil || res.Hits[0].Doc.Code != "MCQUEEN-02" {
		t.Fatalf("UDS Search unexpected: %+v err=%v", res, err)
	}

	// Fail-closed ACL: non-nil empty TenantIDs slice must serialize as [] and return 0 hits.
	emptyRes, err := uds.Search(ctx, "articles", "family", &SearchOptions{
		Filter: &FilterSpec{TenantIDs: []uint32{}},
	})
	if err != nil || len(emptyRes.Hits) != 0 || emptyRes.TotalHits != 0 {
		t.Fatalf("empty TenantIDs slice must fail closed with 0 hits, got %+v err=%v", emptyRes, err)
	}

	ms, err := uds.MultiSearch(ctx, "articles", []MultiSearchItem{
		{Q: "family", SearchOptions: SearchOptions{IncludeDocs: true}},
		{Q: "overtime", SearchOptions: SearchOptions{Limit: 5}},
	})
	if err != nil || len(ms.Results) != 2 || len(ms.Results[0].Hits) != 1 || ms.Results[0].Hits[0].Doc == nil {
		t.Fatalf("MultiSearch unexpected: %+v err=%v", ms, err)
	}

	doc1, err := tcp.GetDoc(ctx, "articles", 1)
	if err != nil || doc1 == nil || doc1.Code != "LAW-001" {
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

	if _, err := tcp.IngestSegment(ctx, "articles", []Doc{
		{ID: 3, TenantID: 7, Category: "policy", Status: "active", Year: 2026, Code: "SEG-03", Title: "Segment Ingest Policy", Body: "Direct immutable segment ingest."},
	}, 1); err != nil {
		t.Fatalf("IngestSegment failed: %v", err)
	}
	if _, err := tcp.DeleteBatch(ctx, "articles", []uint64{2, 3}); err != nil {
		t.Fatalf("DeleteBatch failed: %v", err)
	}
	if _, err := tcp.Compact(ctx, "articles", 1); err != nil {
		t.Fatalf("Compact failed: %v", err)
	}
	stats, err := tcp.Stats(ctx, "articles")
	if err != nil || stats.Meta.DocCount != 1 {
		t.Fatalf("Stats unexpected: %+v err=%v", stats, err)
	}

	// Duplicate index returns typed 409 HTTPError
	_, err = tcp.CreateIndex(ctx, "articles", nil)
	var he *HTTPError
	if !errors.As(err, &he) || he.Status != http.StatusConflict {
		t.Fatalf("expected 409 HTTPError, got %v", err)
	}

	if err := tcp.DeleteIndex(ctx, "articles"); err != nil {
		t.Fatalf("DeleteIndex failed: %v", err)
	}
}
