#!/usr/bin/env bash
set -euo pipefail

# Build release TalonSearch binaries, FFI library, and TypeScript SDK and install
# them into an atomic versioned release directory under
# ${TALONSEARCH_PREFIX:-$HOME/.local}/share/talonsearch/releases/<git_sha>/
# with a single `current` symlink so consumers never observe ABI skew between
# SDK code and libtalonsearch_ffi.

unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
PREFIX="${TALONSEARCH_PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
LIB_DIR="$PREFIX/lib"
SHARE_DIR="$PREFIX/share/talonsearch"
RELEASES_DIR="$SHARE_DIR/releases"
CURRENT_LINK="$SHARE_DIR/current"
BUILD_INFO="$CURRENT_LINK/build-info.json"

MODE="install"
for arg in "$@"; do
  case "$arg" in
    --check)
      MODE="check"
      ;;
    -h | --help)
      cat <<'EOF'
Usage: scripts/install-local.sh [--check]

TALONSEARCH_BUN_ZSTD: the folder that native/bun-zstd/build.ts printed, or empty for the C zstd.
Unset, Bun's zstd is built and used where that is possible.

Builds release talonsearch, talonsearchd, talonsearch-pg-cdc, talonsearch-mysql-cdc,
libtalonsearch_ffi, and the TypeScript SDK, stages them into:
  ${TALONSEARCH_PREFIX:-$HOME/.local}/share/talonsearch/releases/<git_sha>/
flips the atomic `current` symlink, keeps the last 2 releases plus any pinned one (see
scripts/prune-releases.sh), and symlinks
bin/{talonsearch,talonsearchd,talonsearch-pg-cdc,talonsearch-mysql-cdc} and lib/libtalonsearch_ffi.* through it.

Options:
  --check   Exit 0 iff installed binaries, SDK, lib_sha256, and runtime FFI
            talon_version()/talon_build_info() match current repo HEAD; else 1.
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
    SQLITE_LIB_NAME="libtalonsearch_sqlite.dylib"
    ;;
  MINGW* | MSYS* | CYGWIN*)
    LIB_NAME="talonsearch_ffi.dll"
    SQLITE_LIB_NAME="talonsearch_sqlite.dll"
    ;;
  *)
    LIB_NAME="libtalonsearch_ffi.so"
    SQLITE_LIB_NAME="libtalonsearch_sqlite.so"
    ;;
esac

sha256_file() {
  local target="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$target" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$target" | awk '{ print $1 }'
  else
    python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$target"
  fi
}

cd "$REPO_ROOT"

GIT_SHA="$(git rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
if [[ "$GIT_SHA" != "unknown" ]] && [[ -n "$(git status --porcelain --untracked-files=no 2>/dev/null || true)" ]]; then
  GIT_SHA="${GIT_SHA}-dirty"
fi
CRATES_TREE="$(git rev-parse HEAD:crates 2>/dev/null || echo unknown)"
PKG_VERSION="$(awk -F '"' '/^version[[:space:]]*=/ { print $2; exit }' "$REPO_ROOT/Cargo.toml")"
EXPECTED_BUILD_VERSION="${PKG_VERSION}+${GIT_SHA}"

if [[ "$MODE" == "check" ]]; then
  missing=0
  for target_file in \
    "$CURRENT_LINK" \
    "$BIN_DIR/talonsearch" \
    "$BIN_DIR/talonsearchd" \
    "$BIN_DIR/talonsearch-pg-cdc" \
    "$BIN_DIR/talonsearch-mysql-cdc" \
    "$LIB_DIR/$LIB_NAME" \
    "$LIB_DIR/$SQLITE_LIB_NAME" \
    "$CURRENT_LINK/sdk/dist/native.js" \
    "$CURRENT_LINK/sdk/dist/native-bun.js" \
    "$BUILD_INFO"; do
    if [[ ! -e "$target_file" ]]; then
      echo "missing installed artifact: $target_file" >&2
      missing=1
    fi
  done
  if [[ "$missing" -ne 0 ]]; then
    exit 1
  fi

  daemon_ver="$("$BIN_DIR/talonsearchd" --version 2>/dev/null || true)"
  cli_ver="$("$BIN_DIR/talonsearch" --version 2>/dev/null || true)"
  cdc_ver="$("$BIN_DIR/talonsearch-pg-cdc" --version 2>/dev/null || true)"
  mysql_cdc_ver="$("$BIN_DIR/talonsearch-mysql-cdc" --version 2>/dev/null || true)"
  expected_daemon="talonsearchd ${PKG_VERSION} (${GIT_SHA})"
  expected_cli="talonsearch ${PKG_VERSION} (${GIT_SHA})"
  expected_cdc="talonsearch-pg-cdc ${PKG_VERSION} (${GIT_SHA})"
  expected_mysql_cdc="talonsearch-mysql-cdc ${PKG_VERSION} (${GIT_SHA})"

  stale=0
  if [[ "$daemon_ver" != "$expected_daemon" ]]; then
    echo "stale talonsearchd: installed='$daemon_ver' expected='$expected_daemon'" >&2
    stale=1
  fi
  if [[ "$cli_ver" != "$expected_cli" ]]; then
    echo "stale talonsearch: installed='$cli_ver' expected='$expected_cli'" >&2
    stale=1
  fi
  if [[ "$cdc_ver" != "$expected_cdc" ]]; then
    echo "stale talonsearch-pg-cdc: installed='$cdc_ver' expected='$expected_cdc'" >&2
    stale=1
  fi
  if [[ "$mysql_cdc_ver" != "$expected_mysql_cdc" ]]; then
    echo "stale talonsearch-mysql-cdc: installed='$mysql_cdc_ver' expected='$expected_mysql_cdc'" >&2
    stale=1
  fi
  if ! grep -Fq "\"git_sha\": \"${GIT_SHA}\"" "$BUILD_INFO"; then
    echo "stale build-info.json: expected git_sha '${GIT_SHA}'" >&2
    stale=1
  fi

  actual_sha256="$(sha256_file "$LIB_DIR/$LIB_NAME")"
  if ! grep -Fq "\"lib_sha256\": \"${actual_sha256}\"" "$BUILD_INFO"; then
    echo "lib_sha256 mismatch for $LIB_DIR/$LIB_NAME (actual=${actual_sha256})" >&2
    stale=1
  fi

  if command -v python3 >/dev/null 2>&1; then
    ffi_out="$(
      python3 - "$LIB_DIR/$LIB_NAME" "$EXPECTED_BUILD_VERSION" "$GIT_SHA" <<'PY' 2>&1 || true
import ctypes, json, sys
lib_path, want_ver, want_sha = sys.argv[1], sys.argv[2], sys.argv[3]
lib = ctypes.CDLL(lib_path)
lib.talon_version.argtypes = []
lib.talon_version.restype = ctypes.c_char_p
lib.talon_build_info.argtypes = []
lib.talon_build_info.restype = ctypes.c_char_p
got_ver = lib.talon_version().decode("utf-8")
got_info = json.loads(lib.talon_build_info().decode("utf-8"))
if got_ver != want_ver or got_info.get("git_sha") != want_sha or got_info.get("build_version") != want_ver:
    print(f"MISMATCH got_ver={got_ver!r} got_info={got_info!r} want={want_ver!r}")
    sys.exit(1)
print("OK")
PY
    )"
    if [[ "$ffi_out" != "OK" ]]; then
      echo "stale FFI library symbols ($LIB_DIR/$LIB_NAME): $ffi_out" >&2
      stale=1
    fi
  fi

  if [[ "$stale" -ne 0 ]]; then
    echo "Run 'bash scripts/install-local.sh' to sync installed artifacts." >&2
    exit 1
  fi
  echo "talonsearch local install up to date: ${EXPECTED_BUILD_VERSION} (${CURRENT_LINK})"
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

# Bun's zstd where it can be built, unless the caller chose a library, or C with an empty value.
if [[ -z "${TALONSEARCH_BUN_ZSTD+set}" ]] && command -v bun >/dev/null 2>&1; then
  TALONSEARCH_BUN_ZSTD="$(bun native/bun-zstd/build.ts --if-possible)"
fi
export TALONSEARCH_BUN_ZSTD="${TALONSEARCH_BUN_ZSTD:-}"

if command -v nice >/dev/null 2>&1; then
  TALONSEARCH_GIT_SHA="$GIT_SHA" nice -n 10 "$CARGO_BIN" build --release --workspace --locked -j "$JOBS"
else
  TALONSEARCH_GIT_SHA="$GIT_SHA" "$CARGO_BIN" build --release --workspace --locked -j "$JOBS"
fi

if command -v bun >/dev/null 2>&1; then
  bun run build:pkg
elif command -v npm >/dev/null 2>&1; then
  npm run build:pkg
else
  echo "neither bun nor npm found to build packages/talonsearch/dist" >&2
  exit 1
fi

mkdir -p "$BIN_DIR" "$LIB_DIR" "$RELEASES_DIR"

STAGE_DIR="$RELEASES_DIR/.stage-${GIT_SHA}.$$"
RELEASE_DIR="$RELEASES_DIR/${GIT_SHA}"
rm -rf "$STAGE_DIR"
mkdir -p "$STAGE_DIR/bin" "$STAGE_DIR/lib" "$STAGE_DIR/sdk"

cp -f "$REPO_ROOT/target/release/talonsearch" "$STAGE_DIR/bin/talonsearch"
cp -f "$REPO_ROOT/target/release/talonsearchd" "$STAGE_DIR/bin/talonsearchd"
cp -f "$REPO_ROOT/target/release/talonsearch-pg-cdc" "$STAGE_DIR/bin/talonsearch-pg-cdc"
cp -f "$REPO_ROOT/target/release/talonsearch-mysql-cdc" "$STAGE_DIR/bin/talonsearch-mysql-cdc"
cp -f "$REPO_ROOT/target/release/$LIB_NAME" "$STAGE_DIR/lib/$LIB_NAME"
cp -f "$REPO_ROOT/target/release/$SQLITE_LIB_NAME" "$STAGE_DIR/lib/$SQLITE_LIB_NAME"
chmod 0755 "$STAGE_DIR/bin/talonsearch" "$STAGE_DIR/bin/talonsearchd" "$STAGE_DIR/bin/talonsearch-pg-cdc" "$STAGE_DIR/bin/talonsearch-mysql-cdc" "$STAGE_DIR/lib/$LIB_NAME" "$STAGE_DIR/lib/$SQLITE_LIB_NAME"

cp -R "$REPO_ROOT/packages/talonsearch/dist" "$STAGE_DIR/sdk/dist"
cp -f "$REPO_ROOT/packages/talonsearch/package.json" "$STAGE_DIR/sdk/package.json"

LIB_SHA256="$(sha256_file "$STAGE_DIR/lib/$LIB_NAME")"
BUILT_AT_UTC="$(date -u +"%Y-%m-%dT%H:%M:%SZ")"
cat >"$STAGE_DIR/build-info.json" <<EOF
{
  "version": "${PKG_VERSION}",
  "git_sha": "${GIT_SHA}",
  "build_version": "${EXPECTED_BUILD_VERSION}",
  "crates_tree": "${CRATES_TREE}",
  "lib_sha256": "${LIB_SHA256}",
  "profile": "release",
  "built_at_utc": "${BUILT_AT_UTC}",
  "prefix": "${PREFIX}",
  "release_dir": "${RELEASE_DIR}",
  "lib_path": "${CURRENT_LINK}/lib/${LIB_NAME}",
  "sdk_path": "${CURRENT_LINK}/sdk/dist/native.js",
  "sdk_bun_path": "${CURRENT_LINK}/sdk/dist/native-bun.js"
}
EOF
chmod 0644 "$STAGE_DIR/build-info.json"

# Replace release dir cleanly if reinstalling the same git_sha (old unlinked inodes remain valid for running readers).
if [[ -e "$RELEASE_DIR" ]]; then
  OLD_DIR="$RELEASES_DIR/.old-${GIT_SHA}.$$"
  mv "$RELEASE_DIR" "$OLD_DIR"
  mv "$STAGE_DIR" "$RELEASE_DIR"
  rm -rf "$OLD_DIR"
else
  mv "$STAGE_DIR" "$RELEASE_DIR"
fi

# Atomic symlink flip for `current`, plus convenience symlinks in bin/, lib/, and share/.
TMP_LINK="$SHARE_DIR/.current.tmp.$$"
ln -s "releases/${GIT_SHA}" "$TMP_LINK"
mv -Tf "$TMP_LINK" "$CURRENT_LINK"

atomic_symlink() {
  local target="$1"
  local link_path="$2"
  local tmp="${link_path}.tmp.$$"
  ln -s "$target" "$tmp"
  mv -Tf "$tmp" "$link_path"
}

atomic_symlink "$CURRENT_LINK/bin/talonsearch" "$BIN_DIR/talonsearch"
atomic_symlink "$CURRENT_LINK/bin/talonsearchd" "$BIN_DIR/talonsearchd"
atomic_symlink "$CURRENT_LINK/bin/talonsearch-pg-cdc" "$BIN_DIR/talonsearch-pg-cdc"
atomic_symlink "$CURRENT_LINK/bin/talonsearch-mysql-cdc" "$BIN_DIR/talonsearch-mysql-cdc"
atomic_symlink "$CURRENT_LINK/lib/$LIB_NAME" "$LIB_DIR/$LIB_NAME"
atomic_symlink "$CURRENT_LINK/lib/$SQLITE_LIB_NAME" "$LIB_DIR/$SQLITE_LIB_NAME"
atomic_symlink "$CURRENT_LINK/build-info.json" "$SHARE_DIR/build-info.json"

# Keeps the active release, the one before it, and any release a project has pinned.
bash "$REPO_ROOT/scripts/prune-releases.sh" "$SHARE_DIR" "$GIT_SHA" \
  || echo "installed, but old releases were not pruned; see above" >&2

echo "installed talonsearch ${EXPECTED_BUILD_VERSION} -> ${RELEASE_DIR}"
"$BIN_DIR/talonsearch" --version
"$BIN_DIR/talonsearchd" --version
"$BIN_DIR/talonsearch-pg-cdc" --version
"$BIN_DIR/talonsearch-mysql-cdc" --version
