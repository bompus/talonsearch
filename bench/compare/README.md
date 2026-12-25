# The 12-engine comparison

These scripts produce the figures in [docs/benchmarks.md](../../docs/benchmarks.md), which also has the settings and what each number means. Each engine has one script. It builds the index, stops the engine, drops the files from the system's cache, starts it again, times nine kinds of search, reads memory, and then times writing a document and finding it. Every engine is asked for 20 IDs, and for snippets only in the snippet search.

It needs Linux on x86-64 and Bun. The engines are set up for a server with 32 GB of memory, also for few documents: Elasticsearch gets a heap of 16 GB and PostgreSQL 8 GB of buffers. We kept 66 GB free. At 10 million documents, the files to load take 18 GB, and the largest index 27 GB.

## The engines

Unpack them into one directory and name it in `COMPARE_DIR` (default: `tmp/compare` in this repository). None is installed system-wide.

| Engine                  | Version               | Where it goes                                                                  |
| ----------------------- | --------------------- | ------------------------------------------------------------------------------ |
| Elasticsearch           | 9.6.0                 | `elasticsearch-9.6.0/`                                                         |
| Manticore Search        | 32.1.3, Buddy 4.4.11  | `manticore/usr/`, from the server, common, executor, Buddy and tzdata packages |
| Meilisearch             | 1.60.2                | `meilisearch/meilisearch`                                                      |
| ParadeDB pg_search      | 0.28.3                | `pgroot/`                                                                      |
| PGroonga                | 4.1.1, Groonga 16.0.0 | `pgroot/`, with the Groonga libraries and its stem filter                      |
| PostgreSQL              | 19.0                  | `pgroot/`, from the packages of apt.postgresql.org                             |
| Solr                    | 9.11.0                | `solr-9.11.0/`                                                                 |
| Sphinx                  | 3.9.1                 | `sphinx/`                                                                      |
| TigerData pg_textsearch | 1.6.1                 | `pgroot/`                                                                      |
| Typesense               | 30.2                  | `typesense/typesense-server`                                                   |

`dpkg-deb -x package.deb <directory>` unpacks a package without installing it. SQLite is the one in Bun, and TalonSearch is built from this checkout with `cargo build --release --workspace`.

## Running it

```bash
export COMPARE_DIR=/data/engines
bun bench/compare/corpus.ts 200000                        # the documents, once for each size
bash bench/compare/run.sh results "200000" 3              # every engine, 3 rounds
bash bench/compare/run.sh results "200000" 1 "meilisearch typesense"
bun bench/compare/aggregate.ts results                    # medians, spread and match counts
```

- Run nothing else meanwhile, and check that the machine is idle before and after.
- Compare the match counts that `aggregate.ts` prints before the times. Engines that count every match should agree; "not exact" means that the engine stopped before, or that its count has a limit.
- `aggregate.ts results --write` replaces the figures of the page. It needs all three sizes, with 3 runs of each engine, or 2 at 10 million documents. The date comes from the runs. Then run `bun run bench:charts`.
- `DOCS=1000000 bun bench/compare/sqlite-ranked.ts out.json` times SQLite's part-of-a-word search with ranking and counting.
- `BULK=1 bash bench/compare/run.sh bulk "200000" 3` times bulk writes instead of searches: 100,000 more documents, 1,000 at a time, until a search finds the last one. `aggregate.ts bulk` prints the time, the slowest write, and the engine's own memory: at most, how much of that the write added, and five seconds later. TalonSearch embedded and SQLite run inside the test program, whose own memory is in the total, with that of the thread that reads it. Use a directory of its own, because `run.sh` skips runs that a directory already has.
- PGroonga misses matches at 10 million documents when `work_mem` is too small, so PostgreSQL gets 256 MB.
