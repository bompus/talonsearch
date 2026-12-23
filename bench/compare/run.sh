#!/usr/bin/env bash
# Runs engines one after another and saves a JSON file for each run. Skips what is already there, so
# it can be started again. usage: run.sh <out dir> <"sizes"> <rounds> [<"engines">]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"
out=$(cd "$1" && pwd)
engines=${4:-talonsearch_server talonsearch_embedded elasticsearch manticore_rt meilisearch pg_native pg_search pg_textsearch pgroonga solr sphinx sqlite_fts5 typesense}

one() {
  local engine=$1 round=$2 file=$3
  case $engine in
    talonsearch_*) bun "$here/arm-talonsearch.ts" "$round" "${engine#talonsearch_}" "$file" ;;
    sqlite_fts5) bun "$here/arm-sqlite.ts" "$round" "$file" ;;
    pg_native) bun "$here/arm-pg.ts" "$engine" "$round" 15432 "$file" ;;
    pg_textsearch) bun "$here/arm-pg.ts" "$engine" "$round" 15434 "$file" ;;
    pg_search) bun "$here/arm-pg.ts" "$engine" "$round" 15435 "$file" ;;
    pgroonga) bun "$here/arm-pg.ts" "$engine" "$round" 15436 "$file" ;;
    sphinx) bun "$here/arm-sphinx.ts" "$round" "$file" ;;
    manticore_rt) bun "$here/arm-manticore.ts" "$round" 19318 "$file" ;;
    typesense) bun "$here/arm-typesense.ts" "$round" 18108 "$file" ;;
    meilisearch) bun "$here/arm-meilisearch.ts" "$round" 17700 "$file" ;;
    elasticsearch) bun "$here/arm-elasticsearch.ts" "$round" 19200 "$file" ;;
    solr) bun "$here/arm-solr.ts" "$round" 18983 "$file" ;;
    *)
      echo "unknown engine: $engine" >&2
      return 2
      ;;
  esac
}

failed=0
for ((round = 1; round <= $3; round++)); do
  for docs in $2; do
    export DOCS=$docs
    for engine in $engines; do
      file=$out/$engine-$docs-r$round.json
      [ -e "$file" ] && continue
      # Under its own name only when it is whole.
      part=${file%.json}.part.json
      if one "$engine" "$round" "$part" >"${file%.json}.log" 2>&1 && mv "$part" "$file"; then
        echo "$engine, $docs documents, round $round: done"
      else
        echo "$engine, $docs documents, round $round: FAILED, see ${file%.json}.log" >&2
        failed=1
      fi
    done
  done
done
exit "$failed"
