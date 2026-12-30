package talonsearch

import (
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"net/http"
)

const packedType = "application/octet-stream"

// IDsOptions configures SearchIDs: all that decides which documents match, and Limit.
type IDsOptions struct {
	// Structured is a structured search, such as {"kind": "prefix", "prefix": "mu"}, in place of the text.
	Structured   any                `json:"query,omitempty"`
	Filter       Filter             `json:"filter,omitempty"`
	ExcludeTerms []string           `json:"exclude_terms,omitempty"`
	Weights      map[string]float64 `json:"weights,omitempty"`
	// AllowTypos, StrictSyntax, DefaultOperator, PrefixLastTerm, and IncludePrivate do what they do in SearchOptions.
	AllowTypos      bool   `json:"allow_typos,omitempty"`
	StrictSyntax    bool   `json:"strict_syntax,omitempty"`
	DefaultOperator string `json:"default_operator,omitempty"`
	PrefixLastTerm  bool   `json:"prefix_last_term,omitempty"`
	IncludePrivate  bool   `json:"include_private,omitempty"`
	// IncludeScores ranks matching IDs by descending relevance and populates MatchingIDs.Scores.
	IncludeScores bool `json:"include_scores,omitempty"`
	// TypedWordsFirst matches SearchOptions (only valid when IncludeScores is true).
	TypedWordsFirst *bool `json:"typed_words_first,omitempty"`
	// Limit is the most IDs to return: all when it is nil, and none when it points to 0, which only counts.
	// When fewer come back than TotalHits, you do not have all of them.
	Limit *uint64 `json:"limit,omitempty"`
	// SearchTimeoutMS does what it does in SearchOptions.
	SearchTimeoutMS *uint64 `json:"search_timeout_ms,omitempty"`
}

// MatchingIDs has the IDs of the documents that a search matches (unranked unless IDsOptions.IncludeScores is true).
type MatchingIDs struct {
	// IDs rise when unranked, or come in descending score order with IncludeScores. Nil on an index with text IDs.
	IDs []uint64
	// Keys has the IDs on an index with text IDs (ranked with IncludeScores, otherwise unordered).
	Keys []string
	// Scores holds parallel BM25F relevance scores in descending order when IncludeScores is true.
	Scores []float32
	// TotalHits is how many documents match.
	TotalHits uint64
	// SimilarWords is set with IDsOptions.AllowTypos, when a word also found others.
	SimilarWords []SimilarWords
}

type idsRequest struct {
	Q *string `json:"q,omitempty"`
	IDsOptions
}

func newIDsRequest(query string, opts *IDsOptions) (*idsRequest, error) {
	var req idsRequest
	if opts != nil {
		req.IDsOptions = *opts
	}
	if req.Structured == nil {
		req.Q = &query
	} else if query != "" {
		return nil, errors.New("SearchIDs takes a query or IDsOptions.Structured, not both")
	}
	return &req, nil
}

// readIDsJSON reads the JSON of an answer, decoding directly into []uint64 or []string without
// retaining an intermediate []json.RawMessage copy of every element.
func readIDsJSON(raw []byte, numeric bool) (*MatchingIDs, error) {
	if numeric {
		var w struct {
			OK           *bool          `json:"ok"`
			Error        string         `json:"error"`
			TotalHits    uint64         `json:"total_hits"`
			SimilarWords []SimilarWords `json:"similar_words"`
			IDs          []uint64       `json:"ids"`
			Scores       []float32      `json:"scores"`
		}
		if err := json.Unmarshal(raw, &w); err != nil {
			return nil, err
		}
		if w.OK != nil && !*w.OK {
			return nil, errors.New(w.Error)
		}
		return &MatchingIDs{
			IDs:          w.IDs,
			Scores:       w.Scores,
			TotalHits:    w.TotalHits,
			SimilarWords: w.SimilarWords,
		}, nil
	}
	var w struct {
		OK           *bool          `json:"ok"`
		Error        string         `json:"error"`
		TotalHits    uint64         `json:"total_hits"`
		SimilarWords []SimilarWords `json:"similar_words"`
		Keys         []string       `json:"ids"`
		Scores       []float32      `json:"scores"`
	}
	if err := json.Unmarshal(raw, &w); err != nil {
		return nil, err
	}
	if w.OK != nil && !*w.OK {
		return nil, errors.New(w.Error)
	}
	return &MatchingIDs{
		Keys:         w.Keys,
		Scores:       w.Scores,
		TotalHits:    w.TotalHits,
		SimilarWords: w.SimilarWords,
	}, nil
}

// readIDs reads what the engine packs: how many bytes of JSON follow, the JSON, then 8 bytes for each
// ID, low byte first.
func readIDs(packed []byte) (*MatchingIDs, error) {
	if len(packed) < 8 || binary.LittleEndian.Uint64(packed) > uint64(len(packed)-8) {
		return nil, errors.New("the answer with IDs is not whole")
	}
	end := 8 + int(binary.LittleEndian.Uint64(packed))
	found, err := readIDsJSON(packed[8:end], false)
	if err != nil || found.Keys != nil || found.IDs != nil {
		return found, err
	}
	packed = packed[end:]
	found.IDs = make([]uint64, len(packed)/8)
	for i := range found.IDs {
		found.IDs[i] = binary.LittleEndian.Uint64(packed[i*8:])
	}
	return found, nil
}

// SearchIDs finds the IDs of all documents that a search matches, for a database that filters, sorts and
// pages them itself.
func (c *TalonHttpClient) SearchIDs(ctx context.Context, index, query string, opts *IDsOptions) (*MatchingIDs, error) {
	req, err := newIDsRequest(query, opts)
	if err != nil {
		return nil, err
	}
	body, hdr, err := c.sendWithHeaders(ctx, http.MethodPost, indexRoute(index, "ids"), req, packedType)
	if err != nil {
		return nil, err
	}
	// Text IDs and scored IDs come as JSON; unscored numeric IDs come packed.
	if hdr.Get("Content-Type") == packedType {
		return readIDs(body)
	}
	return readIDsJSON(body, hdr.Get("X-TalonSearch-Id-Type") == "number")
}
