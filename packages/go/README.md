# TalonSearch for Go (`github.com/bompus/talonsearch/packages/go`)

Zero-dependency pure-Go (zero-CGO) HTTP/1.1 client for `talonsearchd` over TCP or Unix domain sockets.

## Quick start

```go
package main

import (
	"context"
	"fmt"
	talonsearch "github.com/bompus/talonsearch/packages/go"
)

func main() {
	// TCP or Unix socket (talonsearch.NewClient("", talonsearch.WithUnixSocket("/tmp/talonsearch.sock")))
	client := talonsearch.NewClient("http://127.0.0.1:7700")
	defer client.Close()

	ctx := context.Background()
	_, _ = client.CreateIndex(ctx, "articles", nil)
	_, _ = client.Upsert(ctx, "articles", []talonsearch.Doc{
		{ID: 1, TenantID: 7, Status: "active", Year: 2026, Title: "Paid Family Leave", Body: "..."},
	})
	tenant7 := uint32(7)
	res, err := client.Search(ctx, "articles", `"paid family leave"`, &talonsearch.SearchOptions{
		Limit:         20,
		Filter:        &talonsearch.FilterSpec{TenantID: &tenant7, Status: "active"},
		HighlightBody: true,
	})
	if err != nil {
		panic(err)
	}
	fmt.Println(len(res.Hits), res.TotalHits)
}
```
