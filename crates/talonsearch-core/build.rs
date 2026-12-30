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

/// Minimal SHA-256 (FIPS 180-4) so `build.rs` can locate the cached `native/bun-zstd` archive
/// using the exact same folder digest as `native/bun-zstd/build.ts`, without build-dependencies.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a_2f98,
            0x7137_4491,
            0xb5c0_fbcf,
            0xe9b5_dba5,
            0x3956_c25b,
            0x59f1_11f1,
            0x923f_82a4,
            0xab1c_5ed5,
            0xd807_aa98,
            0x1283_5b01,
            0x2431_85be,
            0x550c_7dc3,
            0x72be_5d74,
            0x80de_b1fe,
            0x9bdc_06a7,
            0xc19b_f174,
            0xe49b_69c1,
            0xefbe_4786,
            0x0fc1_9dc6,
            0x240c_a1cc,
            0x2de9_2c6f,
            0x4a74_84aa,
            0x5cb0_a9dc,
            0x76f9_88da,
            0x983e_5152,
            0xa831_c66d,
            0xb003_27c8,
            0xbf59_7fc7,
            0xc6e0_0bf3,
            0xd5a7_9147,
            0x06ca_6351,
            0x1429_2967,
            0x27b7_0a85,
            0x2e1b_2138,
            0x4d2c_6dfc,
            0x5338_0d13,
            0x650a_7354,
            0x766a_0abb,
            0x81c2_c92e,
            0x9272_2c85,
            0xa2bf_e8a1,
            0xa81a_664b,
            0xc24b_8b70,
            0xc76c_51a3,
            0xd192_e819,
            0xd699_0624,
            0xf40e_3585,
            0x106a_a070,
            0x19a4_c116,
            0x1e37_6c08,
            0x2748_774c,
            0x34b0_bcb5,
            0x391c_0cb3,
            0x4ed8_aa4a,
            0x5b9c_ca4f,
            0x682e_6ff3,
            0x748f_82ee,
            0x78a5_636f,
            0x84c8_7814,
            0x8cc7_0208,
            0x90be_fffa,
            0xa450_6ceb,
            0xbef9_a3f7,
            0xc671_78f2,
        ];
        let mut sched = [0u32; 64];
        for i in 0..16 {
            sched[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = sched[i - 15].rotate_right(7)
                ^ sched[i - 15].rotate_right(18)
                ^ (sched[i - 15] >> 3);
            let s1 = sched[i - 2].rotate_right(17)
                ^ sched[i - 2].rotate_right(19)
                ^ (sched[i - 2] >> 10);
            sched[i] = sched[i - 16].wrapping_add(s0).wrapping_add(sched[i - 7]).wrapping_add(s1);
        }
        let [mut v0, mut v1, mut v2, mut v3, mut v4, mut v5, mut v6, mut v7] = *state;
        for i in 0..64 {
            let s1 = v4.rotate_right(6) ^ v4.rotate_right(11) ^ v4.rotate_right(25);
            let ch = (v4 & v5) ^ ((!v4) & v6);
            let t1 = v7.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(sched[i]);
            let s0 = v0.rotate_right(2) ^ v0.rotate_right(13) ^ v0.rotate_right(22);
            let maj = (v0 & v1) ^ (v0 & v2) ^ (v1 & v2);
            let t2 = s0.wrapping_add(maj);
            v7 = v6;
            v6 = v5;
            v5 = v4;
            v4 = v3.wrapping_add(t1);
            v3 = v2;
            v2 = v1;
            v1 = v0;
            v0 = t1.wrapping_add(t2);
        }
        for (dst, add) in state.iter_mut().zip([v0, v1, v2, v3, v4, v5, v6, v7]) {
            *dst = dst.wrapping_add(add);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u64;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finish_hex(mut self) -> String {
        let bits = self.total_len * 8;
        self.update(&[0x80]);
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bits.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);
        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }
}

/// Returns the cached `native/bun-zstd` directory matching the current repo inputs, if already built.
fn cached_bun_zstd_dir(manifest_dir: &Path) -> Option<PathBuf> {
    const TARGET: &str = "x86_64-unknown-linux-gnu";
    const INPUTS: [&str; 6] =
        ["BUN_COMMIT", "build.ts", "Cargo.toml", "Cargo.lock", "build_options.rs", "src/lib.rs"];
    println!("cargo:rerun-if-env-changed=XDG_CACHE_HOME");
    println!("cargo:rerun-if-env-changed=HOME");
    let bun_zstd = manifest_dir.parent()?.parent()?.join("native/bun-zstd");
    let mut hasher = Sha256::new();
    let mut commit = String::new();
    for rel in INPUTS {
        let path = bun_zstd.join(rel);
        let bytes = std::fs::read(&path).ok()?;
        println!("cargo:rerun-if-changed={}", path.display());
        if rel == "BUN_COMMIT" {
            std::str::from_utf8(&bytes).ok()?.trim().clone_into(&mut commit);
        }
        hasher.update(&bytes);
        hasher.update(b"\0");
    }
    if commit.len() < 9 {
        return None;
    }
    let cache_root = match std::env::var("XDG_CACHE_HOME") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(std::env::var("HOME").ok()?).join(".cache"),
    };
    let digest = hasher.finish_hex();
    let cache_dir = cache_root.join("talonsearch/bun-zstd");
    let dir = cache_dir.join(format!("{}-{TARGET}-{}", &commit[..9], &digest[..12]));
    let archive = dir.join("libtalonsearch_bunzstd.a");
    if archive.is_file() {
        Some(dir)
    } else {
        // Watch only an existing cache folder so adding a new archive later invalidates the build
        // without emitting a missing-path `rerun-if-changed` that forces unconditional rebuilds.
        if cache_dir.is_dir() {
            println!("cargo:rerun-if-changed={}", cache_dir.display());
        }
        None
    }
}

/// `TALONSEARCH_BUN_ZSTD` names the folder with the library that `native/bun-zstd/build.ts` makes.
/// Empty forces C zstd. Unset auto-detects an already-built cached Bun zstd on Linux x86_64 and
/// otherwise falls back to C zstd.
fn link_bun_zstd(manifest_dir: &Path) {
    const LIBRARY: &str = "talonsearch_bunzstd";
    println!("cargo:rustc-check-cfg=cfg(bun_zstd)");
    println!("cargo:rerun-if-env-changed=TALONSEARCH_BUN_ZSTD");
    let explicit = std::env::var_os("TALONSEARCH_BUN_ZSTD");
    let target = std::env::var("TARGET").unwrap_or_default();
    let dir = match explicit {
        Some(v) => PathBuf::from(v),
        None if target == "x86_64-unknown-linux-gnu" => {
            cached_bun_zstd_dir(manifest_dir).unwrap_or_default()
        }
        None => PathBuf::new(),
    };
    if dir.as_os_str().is_empty() {
        println!("cargo:rustc-env=TALONSEARCH_ZSTD=c");
        let is = |name: &str, value: &str| std::env::var(name).is_ok_and(|v| v == value);
        // Empty means that C is wanted. Unset with no cached Bun archive can be an oversight.
        if std::env::var_os("TALONSEARCH_BUN_ZSTD").is_none()
            && is("PROFILE", "release")
            && target == "x86_64-unknown-linux-gnu"
        {
            println!(
                "cargo:warning=a release build with the C zstd, which packs documents more slowly. `bun scripts/ensure-native.mjs` builds with Bun's; TALONSEARCH_BUN_ZSTD= says that C is wanted"
            );
        }
        return;
    }
    let file = dir.join(format!("lib{LIBRARY}.a"));
    assert!(file.is_file(), "TALONSEARCH_BUN_ZSTD is set, but {} does not exist", file.display());
    assert!(
        target == "x86_64-unknown-linux-gnu",
        "TALONSEARCH_BUN_ZSTD is set, but there is no such library for {target}"
    );
    println!("cargo:rerun-if-changed={}", file.display());
    println!("cargo:rustc-link-search=native={}", dir.display());
    println!("cargo:rustc-link-lib=static={LIBRARY}");
    println!("cargo:rustc-cfg=bun_zstd");
    println!("cargo:rustc-env=TALONSEARCH_ZSTD=bun");
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    link_bun_zstd(&manifest_dir);
    println!("cargo:rerun-if-env-changed=TALONSEARCH_GIT_SHA");
    if let Some(git_dir) = resolve_git_dir(&manifest_dir) {
        emit_git_rerun_hints(&git_dir);
    }
    let sha = compute_git_sha(&manifest_dir);
    println!("cargo:rustc-env=TALONSEARCH_GIT_SHA={sha}");
}
