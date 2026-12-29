# TalonSearch for Go (`github.com/bompus/talonsearch/packages/go`)

Zero-dependency Go 1.22+ client with two transports:

- **`TalonHttpClient`** (pure Go, `CGO_ENABLED=0` compatible) — persistent keep-alive HTTP/1.1 client over TCP or Unix domain sockets (`WithUnixSocket`).
- **`TalonNativeIndex`** (zero external deps, runtime `dlopen`/`LoadLibraryA` when `CGO_ENABLED=1`) — in-process search and zero-IPC `OpenReadOnlyLive` (`state.shm`) reader calling `libtalonsearch_ffi` directly via preallocated zero-JSON buffers (`talon_search_filtered`) with zero link-time `CGO_LDFLAGS`.

## Install

The first release is not out yet. Until then, [install it from source](https://github.com/bompus/talonsearch/blob/main/docs/install.md). In-process search needs cgo and the library from that page; the HTTP client needs neither.

## Quick start

```go
package main

import (
	"context"
	"errors"
	"fmt"
	"log"

	talonsearch "github.com/bompus/talonsearch/packages/go"
)

func main() {
	if err := setupArticles(); err != nil {
		log.Fatal("setup:", err)
	}
	if err := searchLive(); err != nil {
		log.Println("in process:", err)
	}
	if err := searchServer(); err != nil {
		log.Println("over HTTP:", err)
	}
}

// Create the index once (if missing) and load a sample document over HTTP / Unix socket
func setupArticles() error {
	ctx := context.Background()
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
		var apiErr *talonsearch.TalonHttpError
		if !errors.As(err, &apiErr) || apiErr.Code != "index_exists" {
			return err
		}
	}
	_, err := client.Upsert(ctx, "articles", []map[string]any{
		{"id": 1, "tenant_id": 7, "status": "active", "title": "Paid Family Leave", "body": "..."},
	})
	return err
}

// Option A: Zero-IPC live reader synced via state.shm (requires CGO_ENABLED=1 + libtalonsearch_ffi)
func searchLive() error {
	live, err := talonsearch.OpenReadOnlyLive("./data/articles", nil)
	if err != nil {
		return err
	}
	defer live.Close()
	res, err := live.Search("family | leave", &talonsearch.SearchOptions{
		Limit:  20,
		Filter: talonsearch.Filter{"tenant_id": 7, "status": "active"},
	})
	if err != nil {
		return err
	}
	fmt.Println(len(res.Hits), res.TotalHits)
	return nil
}

// Option B: Pure-Go zero-CGO HTTP/1.1 or Unix socket client
func searchServer() error {
	client := talonsearch.NewTalonHttpClient("", talonsearch.WithUnixSocket("/tmp/talonsearch.sock"))
	defer client.Close()
	res, err := client.Search(context.Background(), "articles", `"paid family leave"`, &talonsearch.SearchOptions{
		Filter:    talonsearch.Filter{"tenant_id": 7, "status": "active"},
		Highlight: true,
	})
	if err != nil {
		return err
	}
	for _, hit := range res.Hits {
		fmt.Println(hit.HighlightedTitle, hit.Snippet) // with <mark>...</mark> around the matches
	}
	return nil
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
