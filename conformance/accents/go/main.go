// Asks an index the searches of a file and prints the answers. usage: go run . <index> <file>
package main

import (
	"encoding/json"
	"log"
	"os"

	talonsearch "github.com/bompus/talonsearch/packages/go"
)

type hit struct {
	ID      uint64 `json:"id"`
	Snippet string `json:"snippet"`
	Title   string `json:"highlighted_title"`
}

type answer struct {
	Hits         []hit                      `json:"hits"`
	SimilarWords []talonsearch.SimilarWords `json:"similar_words,omitempty"`
	DidYouMean   string                     `json:"did_you_mean,omitempty"`
}

func must[T any](value T, err error) T {
	if err != nil {
		log.Fatal(err)
	}
	return value
}

func read(found *talonsearch.SearchResponse) answer {
	a := answer{Hits: []hit{}, SimilarWords: found.SimilarWords, DidYouMean: found.DidYouMean}
	for _, h := range found.Hits {
		a.Hits = append(a.Hits, hit{h.ID, h.Snippet, h.HighlightedTitle})
	}
	return a
}

func main() {
	var asked struct {
		Searches    [][2]json.RawMessage
		Structured  []map[string]any
		Completions []string
	}
	if err := json.Unmarshal(must(os.ReadFile(os.Args[2])), &asked); err != nil {
		log.Fatal(err)
	}
	index := must(talonsearch.OpenReadOnlyLive(os.Args[1], nil))
	defer index.Close()
	var answers struct {
		Searches    []answer   `json:"searches"`
		Structured  []answer   `json:"structured"`
		Completions [][]string `json:"completions"`
	}
	for _, s := range asked.Searches {
		var q string
		var options talonsearch.SearchOptions
		if err := json.Unmarshal(s[0], &q); err != nil {
			log.Fatal(err)
		}
		if err := json.Unmarshal(s[1], &options); err != nil {
			log.Fatal(err)
		}
		answers.Searches = append(answers.Searches, read(must(index.Search(q, &options))))
	}
	for _, request := range asked.Structured {
		answers.Structured = append(answers.Structured, read(must(index.SearchStructured(request))))
	}
	for _, q := range asked.Completions {
		answers.Completions = append(answers.Completions, must(index.Complete(q, nil)))
	}
	if err := json.NewEncoder(os.Stdout).Encode(answers); err != nil {
		log.Fatal(err)
	}
}
