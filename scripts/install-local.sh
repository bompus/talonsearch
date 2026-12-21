#!/usr/bin/env bash
set -euo pipefail

# Build release TalonSearch binaries and FFI library and install them atomically
# into ${TALONSEARCH_PREFIX:-$HOME/.local} so local consumers always run one
# current build and can verify version drift via `--check`.

unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
PREFIX="${TALONSEARCH_PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
LIB_DIR="$PREFIX/lib"
SHARE_DIR="$PREFIX/share/talonsearch"
BUILD_INFO="$SHARE_DIR/build-info.json"

MODE="install"
for arg in "$@"; do
  case "$arg" in
    --check)
      MODE="check"
      ;;
    -h | --help)
      cat <<'EOF'
Usage: scripts/install-local.sh [--check]

Builds release talonsearchd, talonsearch-pg-cdc, and libtalonsearch_ffi, then
atomically installs them into ${TALONSEARCH_PREFIX:-$HOME/.local}/{bin,lib}
alongside share/talonsearch/build-info.json.

Options:
  --check   Exit 0 iff installed artifacts match the current repo HEAD; else 1.
EOF
      exit 0
      ;;
    *)
      echo "unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

case "$(uname -s)" in
  Darwin)
    LIB_NAME="libtalonsearch_ffi.dylib"
    ;;
  MINGW* | MSYS* | CYGWIN*)
    LIB_NAME="talonsearch_ffi.dll"
    ;;
  *)
    LIB_NAME="libtalonsearch_ffi.so"
    ;;
esac

cd "$REPO_ROOT"

GIT_SHA="$(git rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
if [[ "$GIT_SHA" != "unknown" ]] && [[ -n "$(git status --porcelain --untracked-files=no 2>/dev/null || true)" ]]; then
  GIT_SHA="${GIT_SHA}-dirty"
fi
PKG_VERSION="$(awk -F '"' '/^version[[:space:]]*=/ { print $2; exit }' "$REPO_ROOT/Cargo.toml")"

if [[ "$MODE" == "check" ]]; then
  missing=0
  for target_file in "$BIN_DIR/talonsearchd" "$BIN_DIR/talonsearch-pg-cdc" "$LIB_DIR/$LIB_NAME" "$BUILD_INFO"; do
    if [[ ! -e "$target_file" ]]; then
      echo "missing installed artifact: $target_file" >&2
      missing=1
    fi
  done
  if [[ "$missing" -ne 0 ]]; then
    exit 1
  fi

  daemon_ver="$("$BIN_DIR/talonsearchd" --version 2>/dev/null || true)"
  cdc_ver="$("$BIN_DIR/talonsearch-pg-cdc" --version 2>/dev/null || true)"
  expected_daemon="talonsearchd ${PKG_VERSION} (${GIT_SHA})"
  expected_cdc="talonsearch-pg-cdc ${PKG_VERSION} (${GIT_SHA})"

  stale=0
  if [[ "$daemon_ver" != "$expected_daemon" ]]; then
    echo "stale talonsearchd: installed='$daemon_ver' expected='$expected_daemon'" >&2
    stale=1
  fi
  if [[ "$cdc_ver" != "$expected_cdc" ]]; then
    echo "stale talonsearch-pg-cdc: installed='$cdc_ver' expected='$expected_cdc'" >&2
    stale=1
  fi
  if ! grep -Fq "\"git_sha\": \"${GIT_SHA}\"" "$BUILD_INFO"; then
    echo "stale build-info.json: expected git_sha '${GIT_SHA}'" >&2
    stale=1
  fi
  if [[ "$stale" -ne 0 ]]; then
    echo "Run 'bash scripts/install-local.sh' to sync installed artifacts." >&2
    exit 1
  fi
  echo "talonsearch local install up to date: ${PKG_VERSION}+${GIT_SHA} (${PREFIX})"
  exit 0
fi

CARGO_BIN="${CARGO_BIN:-}"
if [[ -z "$CARGO_BIN" ]]; then
  if command -v cargo >/dev/null 2>&1; then
    CARGO_BIN="$(command -v cargo)"
  elif [[ -x "$HOME/.cargo/bin/cargo" ]]; then
    CARGO_BIN="$HOME/.cargo/bin/cargo"
  else
    echo "cargo not found on PATH or at \$HOME/.cargo/bin/cargo" >&2
    exit 1
  fi
fi

VCPUS="$(getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || echo 2)"
JOBS="$((VCPUS / 2))"
if [[ "$JOBS" -lt 1 ]]; then
  JOBS=1
fi

if command -v nice >/dev/null 2>&1; then
  TALONSEARCH_GIT_SHA="$GIT_SHA" nice -n 10 "$CARGO_BIN" build --release --workspace --locked -j "$JOBS"
else
  TALONSEARCH_GIT_SHA="$GIT_SHA" "$CARGO_BIN" build --release --workspace --locked -j "$JOBS"
fi

mkdir -p "$BIN_DIR" "$LIB_DIR" "$SHARE_DIR"

atomic_install() {
  local src="$1"
  local dst="$2"
  local mode="$3"
  local tmp="${dst}.tmp.$$"
  cp -f "$src" "$tmp"
  chmod "$mode" "$tmp"
  mv -f "$tmp" "$dst"
}

atomic_install "$REPO_ROOT/target/release/talonsearchd" "$BIN_DIR/talonsearchd" 0755
atomic_install "$REPO_ROOT/target/release/talonsearch-pg-cdc" "$BIN_DIR/talonsearch-pg-cdc" 0755
atomic_install "$REPO_ROOT/target/release/$LIB_NAME" "$LIB_DIR/$LIB_NAME" 0755

BUILT_AT_UTC="$(date -u +"%Y-%m-%dT%H:%M:%SZ")"
TMP_INFO="${BUILD_INFO}.tmp.$$"
cat >"$TMP_INFO" <<EOF
{
  "version": "${PKG_VERSION}",
  "git_sha": "${GIT_SHA}",
  "build_version": "${PKG_VERSION}+${GIT_SHA}",
  "built_at_utc": "${BUILT_AT_UTC}",
  "prefix": "${PREFIX}",
  "lib_path": "${LIB_DIR}/${LIB_NAME}"
}
EOF
chmod 0644 "$TMP_INFO"
mv -f "$TMP_INFO" "$BUILD_INFO"

echo "installed talonsearch ${PKG_VERSION}+${GIT_SHA} -> ${PREFIX}"
"$BIN_DIR/talonsearchd" --version
"$BIN_DIR/talonsearch-pg-cdc" --version
