# Finding slow searches

1. `GET /slow` lists the last 128 searches that took 100 ms or longer, newest first: when, which index, how long, the kind of query, how many words, which filters and options. Change the limit with `--slow-ms` (`TALONSEARCH_SLOW_MS`) of `talonsearchd`, or turn it off with `--slow-ms none`. `talonsearch serve` reads `slow_ms` (a number, or `"none"`) and `slow_words` (`true` or `false`) from `talonsearch.json` instead.
2. Run such a search again with `profile: true` to see where the time goes.
3. `GET /metrics` gives totals in the format of Prometheus: search times by index and kind of query, refused searches, documents, segments, documents still in memory, and how often background work ran and failed.

What people searched for is left out of `GET /slow`, because it can be personal data. `--slow-words` (`TALONSEARCH_SLOW_WORDS=1`) keeps the first 2,048 bytes of each query. Neither route needs a login, like the rest of the server, so do not expose them. Both start empty when the server starts.

| Metric                                                                   | Meaning                                                                                                                        |
| ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------ |
| `talonsearch_search_seconds`                                             | Time per search, as a histogram by `index` and `kind`                                                                          |
| `talonsearch_refused_searches_total`                                     | Searches answered with `400`: malformed, or over a limit                                                                       |
| `talonsearch_documents`, `talonsearch_segments`                          | Documents that can be found, and segments on disk                                                                              |
| `talonsearch_memory_documents`                                           | Documents in memory, not yet in a segment                                                                                      |
| `talonsearch_background_runs_total`, `_seconds_total`, `_failures_total` | Background flushes and merges, by `index` and `job`. Failures that keep rising mean the disk is full or cannot be written      |
| `talonsearch_index_stale`                                                | `1` while an index filled from a database may be behind it                                                                     |
| `talonsearch_copy_behind_seconds`, `talonsearch_copy_failures_total`     | On a [copy](several-servers.md): it has every write that the leader had taken this long ago, and how often following it failed |
| `talonsearch_leader_answers`, `talonsearch_leader_failures_total`        | On a copy: `1` if the leader told which indexes it has when it was last asked, and how often it did not                        |
| `talonsearch_copies`, `talonsearch_kept_for_copies_bytes`                | On a leader: servers that copy an index, and bytes of replaced files that they still need                                      |
| `talonsearch_connections`, `talonsearch_build_info`                      | Open connections, and the running version and its `zstd` (`bun` or `c`)                                                        |

## What `profile` shows

`profile: true` shows why a search is slow. The response then has a `profile` with the milliseconds spent in each stage and, for each segment, its time, matches and blocks read. `prepare_ms` is high when words were corrected or a spelling suggested, and when a prefix, substring or typo stands for many words (with one segment and nothing in memory, that time is in the segment), `segments_ms` when words are common, `memory_ms` when many documents were just written, and `finish_ms` when a page has many documents or snippets. `talonsearch/handler` does not accept `profile`, so your visitors cannot ask for it. On an index with a field of your own named `profile`, send it in a `POST` body: in a query string it filters on that field.
