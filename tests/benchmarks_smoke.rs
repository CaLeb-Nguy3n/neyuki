//! Smoke-tests the Milestone 5 benchmark suite (`benchmarks/run.nyk` and all 8
//! workloads under `benchmarks/workloads/`) on the VM, and verifies native
//! LLVM builds when LLVM tools are available (or when `NEYUKI_REQUIRE_LLVM=1`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use serde_json::Value;

const EXPECTED_WORKLOADS: &[&str] = &[
    "binary_trees",
    "fib",
    "nbody",
    "sieve",
    "spectral_norm",
    "strings_json",
    "structs",
    "tables_sort",
];

fn neyuki_exe() -> &'static str {
    env!("CARGO_BIN_EXE_neyuki")
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn require_llvm() -> bool {
    std::env::var_os("NEYUKI_REQUIRE_LLVM").is_some_and(|v| v == "1")
}

fn working_tool(path: PathBuf) -> Option<PathBuf> {
    let works = Command::new(&path)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    if works {
        return Some(path);
    }
    if require_llvm() {
        panic!(
            "NEYUKI_REQUIRE_LLVM=1 but `{}` does not run",
            path.display()
        );
    }
    eprintln!("skipping: `{}` not found", path.display());
    None
}

fn llvm_tool(name: &str) -> Option<PathBuf> {
    working_tool(match std::env::var_os("NEYUKI_LLVM_BIN") {
        Some(dir) => Path::new(&dir).join(name),
        None => PathBuf::from(name),
    })
}

fn clang() -> Option<PathBuf> {
    working_tool(
        std::env::var_os("NEYUKI_CLANG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("clang")),
    )
}

fn nyk_rt() -> &'static Path {
    static LIB: OnceLock<PathBuf> = OnceLock::new();
    LIB.get_or_init(|| {
        let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nyk_rt");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let out = Command::new(cargo)
            .args(["build", "--release", "--quiet", "--manifest-path"])
            .arg(repo_root().join("crates/nyk_rt/Cargo.toml"))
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
    })
}

fn parse_report(stdout: &str, label: &str) -> Value {
    serde_json::from_str(stdout).unwrap_or_else(|e| {
        panic!("invalid JSON from {label}: {e}\nstdout:\n{stdout}");
    })
}

#[test]
fn benchmarks_vm_smoke() {
    let out = Command::new(neyuki_exe())
        .current_dir(repo_root())
        .args([
            "run",
            "benchmarks/run.nyk",
            "--smoke",
            "--iters",
            "1",
            "--warmup",
            "0",
            "--json",
            "--neyuki",
            neyuki_exe(),
        ])
        .output()
        .expect("run benchmarks/run.nyk");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "benchmarks/run.nyk failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let report = parse_report(&stdout, "benchmarks/run.nyk");
    assert_eq!(report["ok"], Value::Bool(true), "ok: {report}");
    assert_eq!(report["mode"], Value::String("smoke".to_string()));

    let workloads = report["workloads"].as_array().expect("workloads");
    assert_eq!(
        workloads.len(),
        EXPECTED_WORKLOADS.len(),
        "expected {} workloads, got {}",
        EXPECTED_WORKLOADS.len(),
        workloads.len()
    );

    for expected_name in EXPECTED_WORKLOADS {
        let entry = workloads
            .iter()
            .find(|w| w["name"].as_str() == Some(*expected_name))
            .unwrap_or_else(|| {
                panic!("missing workload `{expected_name}` in report: {report}");
            });
        assert_eq!(
            entry["ok"],
            Value::Bool(true),
            "workload `{expected_name}` failed: {entry}"
        );
        assert!(
            entry["vm"]["median_ms"].is_number(),
            "workload `{expected_name}` missing vm.median_ms: {entry}"
        );
        let output = entry["output"].as_str().unwrap_or_default();
        assert!(
            !output.is_empty(),
            "workload `{expected_name}` missing output: {entry}"
        );
    }
}

#[test]
fn benchmarks_native_smoke() {
    if llvm_tool("opt").is_none() {
        return;
    }
    let Some(clang_path) = clang() else {
        return;
    };
    let rt_lib = nyk_rt();

    for name in ["fib", "binary_trees"] {
        let out = Command::new(neyuki_exe())
            .current_dir(repo_root())
            .args([
                "run",
                "benchmarks/run.nyk",
                "--smoke",
                "--iters",
                "1",
                "--warmup",
                "0",
                "--native",
                "--filter",
                name,
                "--json",
                "--neyuki",
                neyuki_exe(),
            ])
            .env("NEYUKI_CLANG", &clang_path)
            .env("NEYUKI_RT_LIB", rt_lib)
            .output()
            .expect("run native benchmark smoke");

        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "native benchmark smoke failed for `{name}`\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );

        let report = parse_report(&stdout, name);
        assert_eq!(report["ok"], Value::Bool(true), "ok: {report}");
        assert_eq!(report["native"], Value::Bool(true));

        let workloads = report["workloads"].as_array().expect("workloads");
        assert_eq!(workloads.len(), 1);
        let entry = &workloads[0];
        assert_eq!(entry["name"].as_str(), Some(name));
        assert_eq!(entry["ok"], Value::Bool(true), "entry: {entry}");
        let native = &entry["native"];
        assert_eq!(native["ok"], Value::Bool(true), "native: {native}");
        assert!(
            native["median_ms"].is_number(),
            "missing native median_ms for `{name}`: {native}"
        );
    }
}
