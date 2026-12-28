#!/usr/bin/env bash
# Tests the PHP, Python and Go clients, the SQLite extension and the Node-API package against the
# release binaries in target/release (scripts/ensure-native.mjs builds them). A client whose
# language is not installed is skipped with a notice; with CI=true a missing language fails.
set -euo pipefail
# A temporary folder of its own for all that the tests leave.
if [[ "${TMPDIR:-}" != */talon_check_* ]]; then
  exec bun "$(dirname "$0")/own-temp.ts" bash "$0" "$@"
fi
cd "$(dirname "$0")/.."

# The live example shows these clients. It runs in a browser, so its types are not those of the root.
bun --check --tsconfig-override docs/live/tsconfig.json
bun test docs/live/

have() {
  if command -v "$1" >/dev/null 2>&1; then
    return 0
  fi
  if [[ "${CI:-}" == "true" ]]; then
    echo "$1 is not installed, so the $2 cannot be tested" >&2
    exit 1
  fi
  echo "SKIPPED: $2 ($1 is not installed)" >&2
  return 1
}

have_php_extensions() {
  local name
  for name in curl FFI; do
    if ! php -r "exit(extension_loaded('$name') ? 0 : 1);"; then
      if [[ "${CI:-}" == "true" ]]; then
        echo "PHP has no $name extension, so the PHP client cannot be tested" >&2
        exit 1
      fi
      echo "SKIPPED: PHP client (PHP has no $name extension)" >&2
      return 1
    fi
  done
}

if have php "PHP client" && have_php_extensions; then
  for file in packages/php/src/*.php packages/php/tests/*.php; do
    php -l "$file" >/dev/null
  done
  php -d ffi.enable=true packages/php/tests/run.php
fi

if have python3 "Python client and SQLite extension"; then
  python3 -m unittest discover -s packages/python/tests
  python3 scripts/test-sqlite-ext.py
fi

if have go "Go client"; then
  (
    cd packages/go
    go test -count=1 -race ./...
    CGO_ENABLED=0 go build ./...
  )
fi

if have node "Node-API package"; then
  bun run build:pkg
  node scripts/test-node-napi.mjs
fi
