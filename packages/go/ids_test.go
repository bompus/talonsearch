package talonsearch

import (
	"encoding/binary"
	"fmt"
	"testing"
)

func TestReadIDs(t *testing.T) {
	head := `{"total_hits":3}`
	packed := binary.LittleEndian.AppendUint64(nil, uint64(len(head)))
	packed = append(packed, head...)
	for _, id := range []uint64{0, 7, 1<<64 - 1} {
		packed = binary.LittleEndian.AppendUint64(packed, id)
	}
	found, err := readIDs(packed)
	if err != nil || found.TotalHits != 3 || fmt.Sprint(found.IDs) != "[0 7 18446744073709551615]" {
		t.Fatalf("%+v %v", found, err)
	}
	for _, size := range []int{0, 7, 12} {
		if _, err := readIDs(packed[:size]); err == nil {
			t.Fatalf("%d bytes are no answer", size)
		}
	}
}

func TestReadIDsJSON(t *testing.T) {
	emptyNum, err := readIDsJSON([]byte(`{"total_hits":0,"ids":[],"scores":[]}`), true)
	if err != nil || emptyNum.IDs == nil || len(emptyNum.IDs) != 0 || emptyNum.Keys != nil {
		t.Fatalf("empty numeric JSON: %+v %v", emptyNum, err)
	}
	emptyTxt, err := readIDsJSON([]byte(`{"total_hits":0,"ids":[],"scores":[]}`), false)
	if err != nil || emptyTxt.Keys == nil || len(emptyTxt.Keys) != 0 || emptyTxt.IDs != nil {
		t.Fatalf("empty text JSON: %+v %v", emptyTxt, err)
	}
	large, err := readIDsJSON([]byte(`{"total_hits":2,"ids":[18446744073709551615,9],"scores":[2.5,1.0]}`), true)
	if err != nil || fmt.Sprint(large.IDs) != "[18446744073709551615 9]" || len(large.Scores) != 2 {
		t.Fatalf("large numeric JSON: %+v %v", large, err)
	}
	txt, err := readIDsJSON([]byte(`{"total_hits":1,"ids":["9007199254740993"],"scores":[1.0]}`), false)
	if err != nil || fmt.Sprint(txt.Keys) != "[9007199254740993]" || txt.IDs != nil {
		t.Fatalf("text JSON: %+v %v", txt, err)
	}

	// Verify direct []string decoding does not allocate an intermediate []json.RawMessage copy per ID.
	const n = 500
	buf := make([]byte, 0, n*24)
	buf = append(buf, `{"total_hits":500,"ids":[`...)
	for i := 0; i < n; i++ {
		if i > 0 {
			buf = append(buf, ',')
		}
		buf = append(buf, fmt.Sprintf(`"item-%06d"`, i)...)
	}
	buf = append(buf, `]}`...)
	allocs := testing.AllocsPerRun(5, func() {
		got, err := readIDsJSON(buf, false)
		if err != nil || len(got.Keys) != n {
			t.Fatalf("bulk text JSON: %v %d", err, len(got.Keys))
		}
	})
	if allocs > float64(n+50) {
		t.Fatalf("expected direct []string decode without per-ID RawMessage copy, got %.0f allocs for %d IDs", allocs, n)
	}
}
