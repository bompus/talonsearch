use std::path::{Path, PathBuf};
use std::process::Command;

fn resolve_git_dir(manifest_dir: &Path) -> Option<PathBuf> {
    let mut cur = manifest_dir.to_path_buf();
    loop {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            if let Ok(text) = std::fs::read_to_string(&dot_git) {
                if let Some(rest) = text.trim().strip_prefix("gitdir:") {
                    let p = PathBuf::from(rest.trim());
                    return Some(if p.is_absolute() { p } else { cur.join(p) });
                }
            }
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn emit_git_rerun_hints(git_dir: &Path) {
    let head_path = git_dir.join("HEAD");
    if head_path.exists() {
        println!("cargo:rerun-if-changed={}", head_path.display());
        if let Ok(head) = std::fs::read_to_string(&head_path) {
            if let Some(ref_rel) = head.trim().strip_prefix("ref:") {
                let ref_rel = ref_rel.trim();
                let ref_path = git_dir.join(ref_rel);
                if ref_path.exists() {
                    println!("cargo:rerun-if-changed={}", ref_path.display());
                } else if let Ok(common) = std::fs::read_to_string(git_dir.join("commondir")) {
                    let common_dir = git_dir.join(common.trim());
                    let common_ref = common_dir.join(ref_rel);
                    if common_ref.exists() {
                        println!("cargo:rerun-if-changed={}", common_ref.display());
                    }
                    let packed = common_dir.join("packed-refs");
                    if packed.exists() {
                        println!("cargo:rerun-if-changed={}", packed.display());
                    }
                }
            }
        }
    }
    let packed = git_dir.join("packed-refs");
    if packed.exists() {
        println!("cargo:rerun-if-changed={}", packed.display());
    }
}

fn compute_git_sha(manifest_dir: &Path) -> String {
    if let Ok(v) = std::env::var("TALONSEARCH_GIT_SHA") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let Ok(out) = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(manifest_dir)
        .output()
    else {
        return "unknown".to_owned();
    };
    if !out.status.success() {
        return "unknown".to_owned();
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if sha.is_empty() {
        return "unknown".to_owned();
    }
    let dirty = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .current_dir(manifest_dir)
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty());
    if dirty {
        format!("{sha}-dirty")
    } else {
        sha
    }
}

/// `TALONSEARCH_BUN_ZSTD` names the folder with the library that native/bun-zstd/build.ts makes.
/// Unset or empty, stored documents are packed with the C zstd.
fn link_bun_zstd() {
    const LIBRARY: &str = "talonsearch_bunzstd";
    println!("cargo:rustc-check-cfg=cfg(bun_zstd)");
    println!("cargo:rerun-if-env-changed=TALONSEARCH_BUN_ZSTD");
    let dir = std::env::var("TALONSEARCH_BUN_ZSTD").unwrap_or_default();
    if dir.is_empty() {
        println!("cargo:rustc-env=TALONSEARCH_ZSTD=c");
        let is = |name: &str, value: &str| std::env::var(name).is_ok_and(|v| v == value);
        // Empty means that C is wanted. Unset is easily an oversight, and shows in no test.
        if std::env::var_os("TALONSEARCH_BUN_ZSTD").is_none()
            && is("PROFILE", "release")
            && is("TARGET", "x86_64-unknown-linux-gnu")
        {
            println!(
                "cargo:warning=a release build with the C zstd, which packs documents more slowly. `bun scripts/ensure-native.mjs` builds with Bun's; TALONSEARCH_BUN_ZSTD= says that C is wanted"
            );
        }
        return;
    }
    let file = Path::new(&dir).join(format!("lib{LIBRARY}.a"));
    assert!(file.is_file(), "TALONSEARCH_BUN_ZSTD is set, but {} does not exist", file.display());
    let target = std::env::var("TARGET").unwrap_or_default();
    assert!(
        target == "x86_64-unknown-linux-gnu",
        "TALONSEARCH_BUN_ZSTD is set, but there is no such library for {target}"
    );
    println!("cargo:rerun-if-changed={}", file.display());
    println!("cargo:rustc-link-search=native={dir}");
    println!("cargo:rustc-link-lib=static={LIBRARY}");
    println!("cargo:rustc-cfg=bun_zstd");
    println!("cargo:rustc-env=TALONSEARCH_ZSTD=bun");
}

fn main() {
    link_bun_zstd();
    println!("cargo:rerun-if-env-changed=TALONSEARCH_GIT_SHA");
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    if let Some(git_dir) = resolve_git_dir(&manifest_dir) {
        emit_git_rerun_hints(&git_dir);
    }
    let sha = compute_git_sha(&manifest_dir);
    println!("cargo:rustc-env=TALONSEARCH_GIT_SHA={sha}");
}
