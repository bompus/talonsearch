# TalonSearch for Python (`talonsearch`)

Zero-dependency Python 3.10+ client for [TalonSearch](https://github.com/bompus/talonsearch) with two transports:

- **`TalonNativeIndex`** (stdlib `ctypes`) — in-process search and zero-IPC `open_read_only_live` (`state.shm`) reader calling `libtalonsearch_ffi` directly via preallocated zero-JSON C buffers (`talon_search_fast`), with no PyO3 per-version wheel matrix.
- **`TalonHttpClient`** (stdlib `http.client`) — persistent keep-alive HTTP/1.1 client supporting both TCP and Unix domain sockets (`unix_socket=...`) with zero third-party dependencies.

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
    hits = client.search("articles", '"paid family leave"', highlight_body=True)
```
