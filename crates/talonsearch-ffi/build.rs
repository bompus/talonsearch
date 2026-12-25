//! Keeps the library in memory once it is loaded.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Its threads, and what the allocator does when a thread of the program ends, need the code to
    // stay after `dlclose`.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-z,nodelete");
    }
}
