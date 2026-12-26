# Install

The first release is not out yet, so there is nothing to install from npm, PyPI or the other registries. Build TalonSearch once, then add it to your project from the folder you built it in. This works on Linux and macOS, and you need Git and Rust 1.100 or later:

```bash
git clone https://github.com/bompus/talonsearch ~/talonsearch
cd ~/talonsearch
cargo build --release --workspace
```

The programs `talonsearch` and `talonsearchd` are now in `~/talonsearch/target/release`. They need no installation: run them from there, or copy them to a folder in your `PATH`.

## The library

To search inside your app, TalonSearch loads one file: `libtalonsearch_ffi.so` on Linux, `libtalonsearch_ffi.dylib` on macOS. Put it where every language looks for it:

```bash
mkdir -p ~/.local/lib
cp ~/talonsearch/target/release/libtalonsearch_ffi.so ~/.local/lib/ # macOS: libtalonsearch_ffi.dylib
```

`/usr/local/lib` works too, in every language but TypeScript, and is the place for a PHP or Python web server that runs as another user. If the file is somewhere else, set `TALONSEARCH_LIB_PATH` to its path. Copy it again whenever you update TalonSearch, because the library and the client belong to the same version.

An app that only talks to a server does not need the library.

## Your language

Run these in the folder of your project.

### TypeScript and JavaScript

Needs Bun, to compile the package:

```bash
(cd ~/talonsearch && bun install --frozen-lockfile && bun run build:pkg)
npm install ~/talonsearch/packages/talonsearch
```

`bun add ~/talonsearch/packages/talonsearch` does the same for a Bun project.

### Python

Needs Python 3.10 or later:

```bash
python3 -m venv .venv
.venv/bin/pip install ~/talonsearch/packages/python
```

### PHP

Needs PHP 8.1 or later, with `ext-ffi` to search inside your app or `ext-curl` to use a server:

```bash
composer config repositories.talonsearch path ~/talonsearch
composer require talonsearch/talonsearch:@dev
```

PHP allows FFI on the command line. For a web server, set `ffi.enable=true` in `php.ini`.

### Go

Needs Go 1.22 or later. Searching inside your app also needs cgo, which means a C compiler where you build it; the HTTP client does not.

```bash
go mod edit -replace github.com/bompus/talonsearch/packages/go=$HOME/talonsearch/packages/go
go get github.com/bompus/talonsearch/packages/go
```

### Rust

```bash
cargo add --path ~/talonsearch/crates/talonsearch-core
```

```rust
use std::path::Path;
use talonsearch_core::parser::parse_query;
use talonsearch_core::{DocInput, IndexSchema, TalonEngine};

fn main() -> std::io::Result<()> {
    let notes = TalonEngine::open_or_create(Path::new("notes"), IndexSchema::default())?;
    notes.upsert_live(DocInput { id: 1, title: "Enamel mug".into(), ..DocInput::default() })?;
    let found = notes.search(&parse_query("mugs", 20));
    println!("{}", found.total_hits); // 1
    Ok(())
}
```

### SQLite

Load `~/talonsearch/target/release/libtalonsearch_sqlite` as an extension: [TalonSearch inside SQLite](sqlite.md).

## Remove it

Remove the package with the tool that added it, then delete `~/.local/lib/libtalonsearch_ffi.so` and `~/talonsearch`. Your indexes are in the folders that you chose for them.
