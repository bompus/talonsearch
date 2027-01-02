# Install

Prebuilt packages are published for TypeScript/JavaScript (`npm`), Python (`PyPI`), Go (`go get`), and Docker (`ghcr.io`), with archives for the server, CLI, shared library, SQLite extension, and Android `.aar` on [GitHub Releases](https://github.com/bompus/talonsearch/releases).

- **TypeScript / JavaScript:** `npm install talonsearch` (or `bun add talonsearch`) — includes the matching `@bompus/talonsearch-<os>-<arch>` native binary and the browser WebAssembly build.
- **Python:** `pip install talonsearch` — prebuilt wheels include `libtalonsearch_ffi`.
- **Server & CLI:** `docker pull ghcr.io/bompus/talonsearch` or unpack an archive from [GitHub Releases](https://github.com/bompus/talonsearch/releases).

Need to build from source instead? You need Git and Rust 1.100 or later:

```bash
git clone https://github.com/bompus/talonsearch ~/talonsearch
cd ~/talonsearch
cargo build --release --workspace
```

The programs `talonsearch` and `talonsearchd` are then in `~/talonsearch/target/release` (or unpacked from a release archive). They need no installation. Call them by path from your project folder, or copy them to a folder in your `PATH`.

Keep your data out of `~/talonsearch`, so that you can delete or replace that folder. A program puts its indexes in the folder it is started in, unless you name another:

```bash
~/talonsearch/target/release/talonsearchd --data-dir ~/talonsearch-data
```

## Where it runs

| Part                          | Runs on                                                                                               |
| ----------------------------- | ----------------------------------------------------------------------------------------------------- |
| The programs and the library  | Linux on x86-64 and ARM with glibc 2.34 or later, macOS on Intel and Apple silicon, Windows on x86-64 |
| [In a web page](browser.md)   | Current Chrome, Edge, Firefox and Safari. Tested in Chromium, Firefox and WebKit                      |
| Clients that talk to a server | Wherever their language runs                                                                          |

## The library

To search inside your app, TalonSearch loads one file: `libtalonsearch_ffi.so` on Linux, `libtalonsearch_ffi.dylib` on macOS. Put it where every language looks for it:

```bash
mkdir -p ~/.local/lib
cd ~/.local/lib
cp ~/talonsearch/target/release/libtalonsearch_ffi.so new.so # macOS: .dylib in place of .so
mv new.so libtalonsearch_ffi.so
```

Do the same after each update of TalonSearch, because the library and the client belong to the same version. Don't copy straight over the old file: a program that has it open can crash. If you also have Bun installed, `(cd ~/talonsearch && bun install --frozen-lockfile && bash scripts/install-local.sh)` builds the programs, the library and the TypeScript package and puts them under `~/.local/share/talonsearch` with a folder for each build; run `bash ~/talonsearch/scripts/install-local.sh` again to update.

`/usr/local/lib` works too, in every language but TypeScript, and is the place for a PHP or Python web server that runs as another user. If the file is somewhere else, set `TALONSEARCH_LIB_PATH` to its path.

An app that only talks to a server does not need the library.

## Your language

Run these in the folder of your project.

### TypeScript and JavaScript

```bash
npm install talonsearch
# or: bun add talonsearch
```

This installs the prebuilt `@bompus/talonsearch-<os>-<arch>` native library for Bun and Node.js and the WebAssembly build for [the browser](browser.md). To install from a local source checkout instead, run `(cd ~/talonsearch && bun install --frozen-lockfile && bun run build:pkg)` and `npm install ~/talonsearch/packages/talonsearch` (plus `rustup target add wasm32-unknown-unknown && bun run build:wasm` for a local WASM build, which needs clang).

A program made with `bun build --compile` takes the library beside itself, or in a folder `lib` there, and otherwise the one in `~/.local/lib`. It never takes one from the folder where it is started. Compile it with `--no-compile-autoload-dotenv --no-compile-autoload-bunfig` when people start it in folders that others made: otherwise Bun reads `.env` and `bunfig.toml` there, and these can name code to run.

### Python

Needs Python 3.10 or later:

```bash
pip install talonsearch
```

Prebuilt wheels include `libtalonsearch_ffi` for Linux, macOS, and Windows. To install from a local checkout instead: `.venv/bin/pip install ~/talonsearch/packages/python`.

### PHP

Needs PHP 8.1 or later, with `ext-ffi` to search inside your app or `ext-curl` to use a server. Add the GitHub repository in Composer (or a local checkout):

```bash
composer config repositories.talonsearch vcs https://github.com/bompus/talonsearch
composer require talonsearch/talonsearch:^0.2
```

For `TalonNativeIndex`, place `libtalonsearch_ffi` from the matching [GitHub Release archive](https://github.com/bompus/talonsearch/releases) (or a source build) in `~/.local/lib` or `/usr/local/lib`. PHP allows FFI on the command line. For a web server, set `ffi.enable=true` in `php.ini`.

### Go

Needs Go 1.22 or later. Searching inside your app also needs cgo (a C compiler) and `libtalonsearch_ffi` from the matching [GitHub Release archive](https://github.com/bompus/talonsearch/releases); the HTTP client needs neither.

```bash
go get github.com/bompus/talonsearch/packages/go@v0.2.0
```

### Rust

```bash
cargo add --git https://github.com/bompus/talonsearch --tag v0.2.0 talonsearch-core
```

```rust
use std::path::Path;
use talonsearch_core::parser::parse_query;
use talonsearch_core::{DocInput, IndexSchema, TalonEngine};

fn main() -> std::io::Result<()> {
    let notes = TalonEngine::open_or_create(Path::new("notes"), IndexSchema::default())?;
    notes.upsert_live(DocInput { id: 1, title: "Enamel mug".into(), ..DocInput::default() })?;
    let found = notes.search(&parse_query("mugs", 20))?;
    println!("{}", found.total_hits); // 1
    Ok(())
}
```

For [fields of your own](fields.md) in Rust, import `FieldList` and `DocMapper` from `talonsearch_core`, build `IndexSchema { fields: FieldList::new([("name", "title")]).map_err(std::io::Error::other)?, ..IndexSchema::default() }`, and map JSON documents with `DocMapper`. `StoredDocs` reads every document out of an index, also of an older format; its documentation has an example.

### Kotlin on Android

Download `talonsearch-android-v<version>.aar` (for ARM64 and x86-64, Android 7.0 / API 24 or later) from the GitHub Release and copy it into `app/libs/`, or build it from source with the Android SDK (NDK 27.1.12297006) and Java 17:

```bash
cd ~/talonsearch
export ANDROID_HOME=~/Android/Sdk # where Android Studio puts it on Linux
rustup target add aarch64-linux-android x86_64-linux-android
bash scripts/build-android.sh
mkdir -p ~/MyApp/app/libs
cp packages/android/build/outputs/aar/talonsearch-release.aar ~/MyApp/app/libs/
```

```kotlin
// app/build.gradle.kts
dependencies {
    implementation(files("libs/talonsearch-android-v0.2.0.aar")) // or talonsearch-release.aar when built from source
}
```

[TalonSearch in an Android app](android.md) goes on from here. Phones with a 32-bit system are not supported.

### SQLite

Load `~/talonsearch/target/release/libtalonsearch_sqlite` as an extension: [TalonSearch inside SQLite](sqlite.md).

## The server in Docker

Pull the multi-architecture image (`linux/amd64` and `linux/arm64`) from GitHub Container Registry:

```bash
docker network create talonsearch
docker run -d --name talonsearch --network talonsearch -p 127.0.0.1:7700:7700 -v talonsearch:/data ghcr.io/bompus/talonsearch:latest
```

To build the image locally from your own release build instead (use `linux-arm64` on ARM):

```bash
cd ~/talonsearch
bash scripts/make-archive.sh target/release linux-x64 target/image
docker build --build-arg VERSION=0.2.0 -t talonsearch --build-context health=docker -f docker/Dockerfile target/image
```

The indexes are in the volume `talonsearch`.

**Who can reach it:** the server has no login. Outside a container it listens on loopback only. In this image it listens on every address of the container, because `-p` could not reach it otherwise. Whoever reaches it can read, change and delete every index:

- `-p 127.0.0.1:7700:7700` lets in only programs on this machine. `-p 7700:7700` lets in your whole network.
- Other containers on the same Docker network can always reach it, with or without `-p`. That is why it gets a network of its own here. Add only your app to it.
- With `--network host` it listens on every address of the machine. Add `-e TALONSEARCH_HTTP=127.0.0.1:7700` there.
- If a browser runs on this machine, add `-e TALONSEARCH_ALLOWED_HOSTS=talonsearch`, with the names by which your other containers reach the server, separated by commas. In a container the server needs that list to [keep out pages of other sites](http-api.md#web-pages-and-proxies) fully.

## Remove it

1. Remove the package with the tool that added it.
2. Delete `~/.local/lib/libtalonsearch_ffi.so`.
3. Look for your own files in `~/talonsearch`, such as indexes, backups and a `talonsearch.json`. This prints everything that is not from this repository:

   ```bash
   git -C ~/talonsearch status --short --ignored
   ```

   The folders `target`, `node_modules`, `dist` and `__pycache__` come from building and running it. Stop the programs that use the others, and move those somewhere else, each folder as a whole.

4. Delete `~/talonsearch`. Indexes in other folders stay, and so does the Docker volume.
