//! Consolidated standard integration tests for talonsearch-core.
//! Process-isolated tests (custom global_allocator, RSS/thread checks, set_current_dir) remain standalone binaries.

#[path = "../support/dir.rs"]
mod dir;

mod accents;
mod both_ways;
mod bundle;
mod damaged;
mod export;
mod fold_tables;
mod group_by;
mod guide;
mod heading;
mod hostile_folder;
mod ingest;
mod large;
mod layouts;
mod list_waves;
mod maintenance;
mod manifest_chain;
mod require_customer_filter;
mod shm_health;
mod simulation;
mod snippets;
