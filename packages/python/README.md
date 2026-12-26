# TalonSearch for Python (`talonsearch`)

Zero-dependency Python 3.10+ client for [TalonSearch](https://github.com/bompus/talonsearch) with two transports:

- **`TalonNativeIndex`** (stdlib `ctypes`) — in-process search and zero-IPC `open_read_only_live` (`state.shm`) reader calling `libtalonsearch_ffi` directly via preallocated zero-JSON C buffers (`talon_search_fast`), with no PyO3 per-version wheel matrix.
- **`TalonHttpClient`** (stdlib `http.client`) — persistent keep-alive HTTP/1.1 client supporting both TCP and Unix domain sockets (`unix_socket=...`) with zero third-party dependencies.

## Install

The first release is not out yet. Until then, [install it from source](https://github.com/bompus/talonsearch/blob/main/docs/install.md). `TalonNativeIndex` needs the library from that page; `TalonHttpClient` does not.

## Quick start

```python
from talonsearch import TalonHttpClient, TalonNativeIndex

# Option A: Zero-IPC live reader synced via state.shm
with TalonNativeIndex.open_read_only_live("./data/articles") as idx:
    res = idx.search("family | leave", limit=20, filter={"tenant_id": 7, "status": "active"})
    doc = idx.get_doc(1)

# Option B: Persistent HTTP/1.1 or Unix-socket client
with TalonHttpClient("http://127.0.0.1:7700") as client:
    client.create_index("articles")
    client.upsert("articles", [{"id": 1, "title": "Paid Family Leave", "body": "..."}])
    res = client.search("articles", '"paid family leave"', highlight_body=True)
    for hit in res["hits"]:
        print(hit["highlighted_title"], hit.get("snippet"))  # with <mark>...</mark> around the matches
```

## Adding and changing documents

Both clients have the same calls. The HTTP client takes the index name first.

```python
client.upsert("products", rows)            # one dict, a list, or a generator
client.update("products", 1, {"price": 9})  # only the price changes
client.sync("products", all_rows)          # the index now matches exactly
client.delete("products", [4, 5])
```

Create the index with [`fields`](https://github.com/bompus/talonsearch/blob/main/docs/fields.md) to use your own field names.
