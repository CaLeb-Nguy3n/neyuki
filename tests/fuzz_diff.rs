//! Smoke run of `neyuki fuzz diff`: random programs on the VM and as native
//! builds must print the same. Ignored by default because every case links a
//! native executable; CI runs it with `--ignored` on Linux, where clang is
//! installed. It uses the conservative profile and a fixed seed, so it is
//! reproducible; the unrestricted profile (`NEYUKI_FUZZ_DIFF_EDGES` unset)
//! finds mismatches that are known and tracked separately.

use std::path::{Path, PathBuf};
use std::process::Command;

fn clang_works() -> bool {
    let clang = std::env::var_os("NEYUKI_CLANG").unwrap_or_else(|| "clang".into());
    Command::new(clang)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// `libnyk_rt.a`, built into Cargo's temporary directory for this test.
fn nyk_rt() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nyk_rt_fuzz");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .args(["build", "--release", "--quiet", "--manifest-path"])
        .arg(root.join("crates/nyk_rt/Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        .output()
        .expect("run cargo build for nyk_rt");
    assert!(
        out.status.success(),
        "building nyk_rt failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let name = if cfg!(target_env = "msvc") {
        "nyk_rt.lib"
    } else {
        "libnyk_rt.a"
    };
    target_dir.join("release").join(name)
}

#[test]
#[ignore = "links native executables; run with --ignored (needs clang)"]
fn vm_and_native_agree_on_random_programs() {
    if !clang_works() {
        if std::env::var_os("NEYUKI_REQUIRE_LLVM").is_some_and(|v| v == "1") {
            panic!("NEYUKI_REQUIRE_LLVM=1 but clang does not run");
        }
        eprintln!("skipping: clang not found");
        return;
    }
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fuzz_diff");
    let _ = std::fs::create_dir_all(&scratch);
    let out = Command::new(env!("CARGO_BIN_EXE_neyuki"))
        .args(["fuzz", "diff", "--seconds", "20", "--seed", "1"])
        .env("NEYUKI_RT_LIB", nyk_rt())
        .env("NEYUKI_FUZZ_DIFF_EDGES", "0")
        .current_dir(&scratch)
        .output()
        .expect("run neyuki fuzz diff");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "neyuki fuzz diff failed:\n{}\n{}",
        stdout,
        stderr
    );
}
