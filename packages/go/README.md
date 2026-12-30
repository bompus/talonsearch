# TalonSearch for Go (`github.com/bompus/talonsearch/packages/go`)

Zero-dependency Go 1.22+ client with two transports:

- **`TalonHttpClient`** (pure Go, `CGO_ENABLED=0` compatible) — persistent keep-alive HTTP/1.1 client over TCP or Unix domain sockets (`WithUnixSocket`).
- **`TalonNativeIndex`** (zero external deps, runtime `dlopen`/`LoadLibraryA` when `CGO_ENABLED=1`) — in-process search and zero-IPC `OpenReadOnlyLive` (`state.shm`) reader calling `libtalonsearch_ffi` directly via preallocated zero-JSON buffers (`talon_search_filtered`) with zero link-time `CGO_LDFLAGS`.

## Install

```bash
go get github.com/bompus/talonsearch/packages/go@v0.1.1
```

In-process search (`TalonNativeIndex`) needs cgo and `libtalonsearch_ffi` from the matching [GitHub Release archive](https://github.com/bompus/talonsearch/releases); the HTTP client needs neither. See [Install](https://docs.bompus.com/talonsearch/install/).

## Quick start

### HTTP / Unix socket (pure Go, `CGO_ENABLED=0`)

```go
package main

import (
	"context"
	"fmt"
	"log"

	talonsearch "github.com/bompus/talonsearch/packages/go"
)

func main() {
	ctx := context.Background()
	// Omit WithUnixSocket to connect over TCP (default http://127.0.0.1:7700).
	client := talonsearch.NewTalonHttpClient("", talonsearch.WithUnixSocket("/tmp/talonsearch.sock"))
	defer client.Close()

	if _, err := client.CreateIndex(ctx, "articles", &talonsearch.CreateIndexOptions{
		Schema: &talonsearch.Schema{
			Fields: talonsearch.Fields{
				{Name: "title", Is: "title"}, {Name: "body", Is: "text"},
				{Name: "status", Is: "filter"}, {Name: "tenant_id", Is: "customer"},
			},
		},
	}); err != nil {
		log.Fatal(err)
	}
	if _, err := client.Upsert(ctx, "articles", []map[string]any{
		{"id": 1, "tenant_id": 7, "status": "active", "title": "Paid Family Leave", "body": "..."},
	}); err != nil {
		log.Fatal(err)
	}
	res, err := client.Search(ctx, "articles", `"paid family leave"`, &talonsearch.SearchOptions{
		Filter:    talonsearch.Filter{"tenant_id": 7, "status": "active"},
		Highlight: true,
	})
	if err != nil {
		log.Fatal(err)
	}
	for _, hit := range res.Hits {
		fmt.Println(hit.HighlightedTitle, hit.Snippet) // with <mark>...</mark> around the matches
	}
}
```

### In-process & zero-IPC live reader (`CGO_ENABLED=1` + `libtalonsearch_ffi`)

Opens an existing index directory directly via `state.shm`, with no HTTP server or socket needed:

```go
package main

import (
	"fmt"
	"log"

	talonsearch "github.com/bompus/talonsearch/packages/go"
)

func main() {
	live, err := talonsearch.OpenReadOnlyLive("./data/articles", nil)
	if err != nil {
		log.Fatal(err)
	}
	defer live.Close()

	res, err := live.Search("family | leave", &talonsearch.SearchOptions{
		Limit:  20,
		Filter: talonsearch.Filter{"tenant_id": 7, "status": "active"},
	})
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println(len(res.Hits), res.TotalHits)
}
```

## All matching IDs, for your database

`SearchIDs` returns every ID that a search matches, not ranked, so that your database can filter, sort and page:

```go
found, err := client.SearchIDs(ctx, "articles", "family leave", nil)
if err != nil {
	return err
}
rows, err := db.QueryContext(ctx, "SELECT * FROM articles WHERE id = ANY($1) ORDER BY created LIMIT 20", found.IDs)
```

This driver is pgx, which takes the slice as an array. On an index with text IDs they are in `found.Keys`. [More about it](https://github.com/bompus/talonsearch/blob/main/docs/searching.md#all-matching-ids-for-your-database).

## Adding and changing documents

Both clients have the same calls. The HTTP client takes a context and the index name first. Documents can be your own structs or maps.

```go
n, err := client.Upsert(ctx, "products", rows)
found, err := client.Update(ctx, "products", 1, map[string]any{"price": 9}) // only the price changes
report, err := client.Sync(ctx, "products", allRows, nil)                    // the index now matches exactly
err = client.Delete(ctx, "products", 4, 5)
```

`BeginSync` streams documents from a cursor. Create the index with [`Schema.Fields`](https://github.com/bompus/talonsearch/blob/main/docs/fields.md) to say what each field of your documents is, then read documents with `GetInto` and `SearchHit.DecodeDoc`.
