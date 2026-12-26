#!/usr/bin/env bash
# Prints `<digest>  <artifact>/<file>` for each file that a job of publish.yml uploads. Jobs pass it
# on as an output, and scripts/take-built.ts takes no other file.
#   sha256s.sh <artifact> <file>...
set -euo pipefail

artifact="$1"
shift
for file in "$@"; do
  # From standard input, because shasum on Windows would add a mark to the name.
  digest="$(shasum -a 256 <"$file" | cut -d ' ' -f 1)"
  echo "$digest  $artifact/$(basename "$file")"
done
