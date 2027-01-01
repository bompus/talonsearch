//! Bun's memory allocator. It has mimalloc's C interface. `README.md` has the design and the locking rules.
#![no_std]
#![deny(unsafe_code)]
#![cfg_attr(bun_asan, feature(sanitize))]

extern crate std;

mod arena;
#[forbid(unsafe_code)]
mod bitmap;
#[forbid(unsafe_code)]
mod bits;
#[allow(unsafe_code)]
mod block;
#[allow(unsafe_code)]
mod capi;
#[allow(unsafe_code)]
mod cell;
#[forbid(unsafe_code)]
mod class;
#[allow(unsafe_code)]
mod cpu;
#[forbid(unsafe_code)]
mod domain;
#[forbid(unsafe_code)]
mod free;
#[allow(unsafe_code)]
mod global;
mod heap;
#[forbid(unsafe_code)]
mod huge;
#[forbid(unsafe_code)]
mod inbox;
#[forbid(unsafe_code)]
mod list;
#[forbid(unsafe_code)]
mod lock;
#[forbid(unsafe_code)]
mod map;
#[allow(unsafe_code)]
mod meta;
#[forbid(unsafe_code)]
mod options;
#[forbid(unsafe_code)]
mod orphans;
#[allow(unsafe_code)]
mod os;
mod page;
#[allow(unsafe_code)]
pub mod patient;
#[forbid(unsafe_code)]
mod profile;
#[forbid(unsafe_code)]
mod report;
#[cfg(all(test, target_os = "linux"))]
#[path = "tests/process/resident.rs"]
mod resident;
#[forbid(unsafe_code)]
mod run;
#[forbid(unsafe_code)]
mod sample;
#[forbid(unsafe_code)]
mod scavenger;
#[forbid(unsafe_code)]
mod shard;
#[forbid(unsafe_code)]
mod slab;
mod spares;
#[forbid(unsafe_code)]
mod stats;
mod sweep;
#[forbid(unsafe_code)]
mod thread;

pub use capi::*;
pub use global::Global;
pub use options::Opt;
