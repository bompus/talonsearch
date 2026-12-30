//! Consolidated standard integration tests for talonsearch-core.
//! Process-isolated tests (custom global_allocator, RSS/thread checks, set_current_dir) remain standalone binaries.

#[path = "../support/dir.rs"]
mod dir;

mod accents;
mod both_ways;
mod damaged;
mod export;
mod fold_tables;
mod guide;
mod hostile_folder;
mod ingest;
mod large;
mod layouts;
mod list_waves;
mod live_reader;
mod maintenance;
mod snippets;
mod waits;
