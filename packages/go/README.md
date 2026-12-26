# TalonSearch for Go (`github.com/bompus/talonsearch/packages/go`)

Zero-dependency Go 1.22+ client with two transports:

- **`TalonHttpClient`** (pure Go, `CGO_ENABLED=0` compatible) — persistent keep-alive HTTP/1.1 client over TCP or Unix domain sockets (`WithUnixSocket`).
- **`TalonNativeIndex`** (zero external deps, runtime `dlopen`/`LoadLibraryA` when `CGO_ENABLED=1`) — in-process search and zero-IPC `OpenReadOnlyLive` (`state.shm`) reader calling `libtalonsearch_ffi` directly via preallocated zero-JSON buffers (`talon_search_fast`) with zero link-time `CGO_LDFLAGS`.

## Install

The first release is not out yet. Until then, [install it from source](https://github.com/bompus/talonsearch/blob/main/docs/install.md). In-process search needs cgo and the library from that page; the HTTP client needs neither.

## Quick start

```go
package main

import (
	"context"
	"fmt"
	"log"

	talonsearch "github.com/bompus/talonsearch/packages/go"
)

func main() {
	if err := searchLive(); err != nil {
		log.Println("in process:", err)
	}
	if err := searchServer(); err != nil {
		log.Println("over HTTP:", err)
	}
}

// Option A: Zero-IPC live reader synced via state.shm (requires CGO_ENABLED=1 + libtalonsearch_ffi)
func searchLive() error {
	live, err := talonsearch.OpenReadOnlyLive("./data/articles", nil)
	if err != nil {
		return err
	}
	defer live.Close()
	tenant7 := uint32(7)
	res, err := live.Search("family | leave", &talonsearch.SearchOptions{
		Limit:  20,
		Filter: &talonsearch.FilterSpec{TenantID: &tenant7, Status: "active"},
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

This driver is pgx, which takes the slice as an array. On an index with string IDs they are in `found.Keys`. [More about it](https://github.com/bompus/talonsearch/blob/main/docs/searching.md#all-matching-ids-for-your-database).

## Adding and changing documents

Both clients have the same calls. The HTTP client takes a context and the index name first. Documents can be your own structs or maps.

```go
n, err := client.Upsert(ctx, "products", rows)
found, err := client.Update(ctx, "products", 1, map[string]any{"price": 9}) // only the price changes
report, err := client.Sync(ctx, "products", allRows, nil)                    // the index now matches exactly
err = client.Delete(ctx, "products", 4, 5)
```

`BeginSync` streams documents from a cursor. Create the index with [`Schema.Fields`](https://github.com/bompus/talonsearch/blob/main/docs/fields.md) to use your own field names, then read documents with `GetInto` and `SearchHit.DecodeDoc`.
