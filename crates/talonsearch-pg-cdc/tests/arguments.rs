//! What the program does with its arguments before it opens anything.

use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_talonsearch-pg-cdc"))
        .args(args)
        .env("DATABASE_URL", "not a url")
        .output()
        .unwrap()
}

#[test]
fn a_value_is_not_taken_for_an_option() {
    for value in ["-V", "--version", "-h", "--help"] {
        let out = run(&["--password", value]);
        assert!(!out.status.success(), "{value}");
        assert!(out.stdout.is_empty(), "{value}");
    }
}

#[test]
fn help_and_version_need_no_settings() {
    for (flag, text) in [("-V", talonsearch_core::VERSION), ("--help", "--password <pw>")] {
        let out = run(&["--password", "-V", flag]);
        assert!(out.status.success(), "{flag}");
        assert!(String::from_utf8_lossy(&out.stdout).contains(text), "{flag}");
    }
}
