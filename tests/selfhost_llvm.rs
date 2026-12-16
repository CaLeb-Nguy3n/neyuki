//! Integration tests for the self-hosted Neyuki compiler (`selfhost/`).
//!
//! Verifies:
//! 1. `selfhost/test.nyk` passes on the VM (lexer, parser, self-parsing all
//!    `selfhost/*.nyk` modules, and LLVM IR emission).
//! 2. `neyuki lint --json` reports zero warnings/errors on `selfhost/*.nyk`.
//! 3. Programs compiled by `selfhost/main.nyk` to LLVM IR verify with
//!    `opt -passes=verify` and produce identical stdout to the Rust VM under
//!    both `lli` (builtin runtime) and `clang` + `libnyk_rt` (extern runtime).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn neyuki() -> Command {
    Command::new(env!("CARGO_BIN_EXE_neyuki"))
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
        let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("selfhost_nyk_rt");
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

fn scratch_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "neyuki-selfhost-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        name
    ));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn host_native_libs() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["-lSystem", "-lc", "-lm"]
    } else if cfg!(all(target_os = "windows", target_env = "gnu")) {
        &[
            "-lkernel32",
            "-ladvapi32",
            "-lntdll",
            "-luserenv",
            "-lws2_32",
            "-ldbghelp",
            "-lsynchronization",
            "-lmingwex",
            "-lmsvcrt",
        ]
    } else if cfg!(target_os = "windows") {
        &[
            "-lkernel32",
            "-ladvapi32",
            "-lntdll",
            "-luserenv",
            "-lws2_32",
            "-ldbghelp",
            "-lsynchronization",
        ]
    } else {
        &[
            "-lgcc_s",
            "-lutil",
            "-lrt",
            "-lpthread",
            "-lm",
            "-ldl",
            "-lc",
        ]
    }
}

fn emit_selfhost_ir(dir: &Path, script: &Path, mode: &str, opt: &Path) -> PathBuf {
    let ll = dir.join(format!("selfhost_{}.ll", mode));
    let out = neyuki()
        .current_dir(repo_root())
        .arg(repo_root().join("selfhost/main.nyk"))
        .arg("--")
        .arg(format!("--runtime={}", mode))
        .arg(script)
        .arg(&ll)
        .output()
        .expect("run selfhost/main.nyk");
    assert!(
        out.status.success(),
        "selfhost/main.nyk ({}) failed:\nstdout: {}\nstderr: {}",
        mode,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let verify = Command::new(opt)
        .args(["-passes=verify", "-disable-output"])
        .arg(&ll)
        .output()
        .expect("run opt -passes=verify");
    assert!(
        verify.status.success(),
        "selfhost emitted invalid LLVM IR ({}):\n{}\n--- IR ---\n{}",
        mode,
        String::from_utf8_lossy(&verify.stderr),
        std::fs::read_to_string(&ll).unwrap_or_default()
    );
    ll
}

fn check_selfhost_parity(name: &str, src: &str, run_builtin: bool) {
    let Some(opt) = llvm_tool("opt") else {
        return;
    };
    let dir = scratch_dir(name);
    let script = dir.join(format!("{}.nyk", name));
    std::fs::write(&script, src).expect("write test script");

    let vm_out = neyuki().arg(&script).output().expect("run script on VM");
    assert!(
        vm_out.status.success(),
        "VM failed on {}:\n{}",
        name,
        String::from_utf8_lossy(&vm_out.stderr)
    );
    let expected = String::from_utf8_lossy(&vm_out.stdout).into_owned();

    if run_builtin {
        let ll_builtin = emit_selfhost_ir(&dir, &script, "builtin", &opt);
        if let Some(lli) = llvm_tool("lli") {
            let lli_out = Command::new(lli)
                .arg(&ll_builtin)
                .output()
                .expect("run lli");
            assert!(
                lli_out.status.success(),
                "lli failed on {}:\n{}",
                name,
                String::from_utf8_lossy(&lli_out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&lli_out.stdout),
                expected,
                "builtin lli stdout mismatch on {}",
                name
            );
        }
    }

    let ll_extern = emit_selfhost_ir(&dir, &script, "extern", &opt);
    if let Some(cc) = clang() {
        let exe = dir.join(if cfg!(windows) { "app.exe" } else { "app" });
        let build = Command::new(cc)
            .args(["-Wno-override-module", "-O2"])
            .arg(&ll_extern)
            .arg(nyk_rt())
            .args(host_native_libs())
            .arg("-o")
            .arg(&exe)
            .output()
            .expect("compile selfhost LLVM IR with clang");
        assert!(
            build.status.success(),
            "clang link failed on {}:\nstdout: {}\nstderr: {}",
            name,
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&exe).output().expect("run native executable");
        assert!(
            run.status.success(),
            "native executable failed on {}:\n{}",
            name,
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            expected,
            "extern native stdout mismatch on {}",
            name
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn selfhost_unit_and_self_parse_tests_pass() {
    let out = neyuki()
        .current_dir(repo_root())
        .arg(repo_root().join("selfhost/test.nyk"))
        .output()
        .expect("run selfhost/test.nyk");
    assert!(
        out.status.success(),
        "selfhost/test.nyk failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn selfhost_sources_lint_clean() {
    for rel in [
        "selfhost/lexer.nyk",
        "selfhost/parser.nyk",
        "selfhost/emit_llvm.nyk",
        "selfhost/main.nyk",
        "selfhost/test.nyk",
    ] {
        let out = neyuki()
            .current_dir(repo_root())
            .args(["lint", "--json"])
            .arg(repo_root().join(rel))
            .output()
            .expect("run neyuki lint");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            "[]",
            "neyuki lint reported diagnostics for {}:\n{}",
            rel,
            stdout
        );
    }
}

#[test]
fn selfhost_compiles_arithmetic_control_flow_and_recursion() {
    check_selfhost_parity(
        "arith_flow_rec",
        "\
local function fib(n)
    if n <= 1 then return n end
    return fib(n - 1) + fib(n - 2)
end
local sum = 0
for i = 1, 10 do
    if i % 2 == 0 then
        continue
    end
    sum = sum + i
end
local x = 0
while x < 5 do
    x += 1
    if x == 4 then break end
end
local y = 0
repeat
    y = y + 2
until y >= 6
print(fib(10), sum, x, y, 10 // 3, -(2 ^ 2), 2 ^ (3 ^ 2), nil ?? 42)
",
        true,
    );
}

#[test]
fn selfhost_compiles_closures_tables_and_iteration() {
    check_selfhost_parity(
        "closures_tables_iter",
        "\
local function makeCounter(start)
    local n = start
    return function(step)
        n = n + step
        return n
    end
end
local c = makeCounter(10)
print(c(1), c(5), c(-2))

local t = { 10, 20, a = 3, b = 4 }
function t:sum()
    return self[1] + self[2] + self.a + self.b
end
local acc = 0
for v in pairs(t) do
    if type(v) == \"number\" then
        acc = acc + v
    end
end
local isum = 0
for i, v in ipairs(t) do
    isum = isum + i * v
end
local function multi(a, b)
    return a + b, a * b
end
local s, p = multi(3, 4)
print(t:sum(), acc, isum, s, p, #\"hello\" .. \"!\" .. \"?\")
",
        false,
    );
}

#[test]
fn selfhost_builds_natively_and_compiles_via_stdin() {
    let (Some(opt), Some(lli), Some(cc)) = (llvm_tool("opt"), llvm_tool("lli"), clang()) else {
        return;
    };
    let dir = scratch_dir("native_selfhost");
    let native_compiler = dir.join(if cfg!(windows) {
        "neyukic.exe"
    } else {
        "neyukic"
    });
    let build = neyuki()
        .current_dir(repo_root())
        .args(["build", "--native"])
        .arg(repo_root().join("selfhost/main.nyk"))
        .arg("-o")
        .arg(&native_compiler)
        .env("NEYUKI_CLANG", &cc)
        .env("NEYUKI_RT_LIB", nyk_rt())
        .output()
        .expect("build selfhost/main.nyk natively");
    assert!(
        build.status.success(),
        "neyuki build --native selfhost/main.nyk failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let program = "\
local function fact(n)
    if n <= 1 then return 1 end
    return n * fact(n - 1)
end
local total = 0
for i = 1, 5 do
    total = total + fact(i)
end
print(fact(6), total)
";
    let mut child = Command::new(&native_compiler)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn native selfhost compiler");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(program.as_bytes())
        .expect("write program to native selfhost stdin");
    let compiled = child
        .wait_with_output()
        .expect("wait for native selfhost compiler");
    assert!(
        compiled.status.success(),
        "native selfhost compiler failed:\nstderr: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let ll_path = dir.join("from_native.ll");
    std::fs::write(&ll_path, &compiled.stdout).expect("write emitted IR");
    let verify = Command::new(&opt)
        .args(["-passes=verify", "-disable-output"])
        .arg(&ll_path)
        .output()
        .expect("run opt -passes=verify");
    assert!(
        verify.status.success(),
        "native selfhost emitted invalid IR:\n{}\n--- IR ---\n{}",
        String::from_utf8_lossy(&verify.stderr),
        String::from_utf8_lossy(&compiled.stdout)
    );

    let lli_out = Command::new(&lli)
        .arg(&ll_path)
        .output()
        .expect("run lli on native selfhost IR");
    assert!(
        lli_out.status.success(),
        "lli failed:\n{}",
        String::from_utf8_lossy(&lli_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&lli_out.stdout), "720\t153\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn selfhost_three_stage_bootstrap_reaches_fixed_point() {
    let (Some(opt), Some(lli), Some(cc)) = (llvm_tool("opt"), llvm_tool("lli"), clang()) else {
        return;
    };
    let dir = scratch_dir("three_stage_bootstrap");
    let exe_suffix = if cfg!(windows) { ".exe" } else { "" };

    // Stage 0 (Rust `neyuki build --native`) -> Stage 1 native compiler.
    let stage1 = dir.join(format!("neyukic_stage1{}", exe_suffix));
    let build1 = neyuki()
        .current_dir(repo_root())
        .args(["build", "--native"])
        .arg(repo_root().join("selfhost/main.nyk"))
        .arg("-o")
        .arg(&stage1)
        .env("NEYUKI_CLANG", &cc)
        .env("NEYUKI_RT_LIB", nyk_rt())
        .output()
        .expect("stage0 build of stage1");
    assert!(
        build1.status.success(),
        "stage0 -> stage1 build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build1.stdout),
        String::from_utf8_lossy(&build1.stderr)
    );

    let run_stage_compiler = |compiler: &Path, input: &str, label: &str| -> Vec<u8> {
        let mut child = Command::new(compiler)
            .current_dir(repo_root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {} failed: {}", label, e));
        child
            .stdin
            .take()
            .expect("stdin pipe")
            .write_all(input.as_bytes())
            .expect("write stdin");
        let out = child.wait_with_output().expect("wait for stage compiler");
        assert!(
            out.status.success(),
            "{} failed:\nstderr: {}",
            label,
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };

    // Stage 1 (native Neyuki) compiles `selfhost/main.nyk` + all required modules -> stage2.ll.
    let directive = "--!compile-file extern selfhost/main.nyk\n";
    let stage2_ll = run_stage_compiler(&stage1, directive, "stage1 -> stage2.ll");
    let stage2_ll_path = dir.join("stage2.ll");
    std::fs::write(&stage2_ll_path, &stage2_ll).expect("write stage2.ll");

    let verify2 = Command::new(&opt)
        .args(["-passes=verify", "-disable-output"])
        .arg(&stage2_ll_path)
        .output()
        .expect("verify stage2.ll");
    assert!(
        verify2.status.success(),
        "stage2.ll failed opt -passes=verify:\n{}",
        String::from_utf8_lossy(&verify2.stderr)
    );

    // Link stage2.ll with clang + libnyk_rt -> Stage 2 native self-hosted compiler.
    let stage2 = dir.join(format!("neyukic_stage2{}", exe_suffix));
    let link2 = Command::new(&cc)
        .args(["-Wno-override-module", "-O2"])
        .arg(&stage2_ll_path)
        .arg(nyk_rt())
        .args(host_native_libs())
        .arg("-o")
        .arg(&stage2)
        .output()
        .expect("link stage2");
    assert!(
        link2.status.success(),
        "linking stage2 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&link2.stdout),
        String::from_utf8_lossy(&link2.stderr)
    );

    // Stage 2 (self-compiled!) compiles `selfhost/main.nyk` again -> stage3.ll.
    let stage3_ll = run_stage_compiler(&stage2, directive, "stage2 -> stage3.ll");
    let stage3_ll_path = dir.join("stage3.ll");
    std::fs::write(&stage3_ll_path, &stage3_ll).expect("write stage3.ll");

    let verify3 = Command::new(&opt)
        .args(["-passes=verify", "-disable-output"])
        .arg(&stage3_ll_path)
        .output()
        .expect("verify stage3.ll");
    assert!(
        verify3.status.success(),
        "stage3.ll failed opt -passes=verify:\n{}",
        String::from_utf8_lossy(&verify3.stderr)
    );

    // Fixed-point check: stage1 and stage2 must emit byte-for-byte identical LLVM IR.
    assert_eq!(
        stage2_ll,
        stage3_ll,
        "bootstrap fixed-point mismatch: stage2.ll ({} bytes) != stage3.ll ({} bytes)",
        stage2_ll.len(),
        stage3_ll.len()
    );

    // Smoke-check stage2 compiling a fresh Neyuki program end-to-end.
    let sample_ll = run_stage_compiler(
        &stage2,
        "local function sq(x) return x * x end\nprint(sq(12))\n",
        "stage2 sample",
    );
    let sample_ll_path = dir.join("sample_from_stage2.ll");
    std::fs::write(&sample_ll_path, &sample_ll).expect("write sample_from_stage2.ll");
    let lli_out = Command::new(&lli)
        .arg(&sample_ll_path)
        .output()
        .expect("run lli on stage2 sample");
    assert!(
        lli_out.status.success(),
        "lli failed on stage2 sample:\n{}",
        String::from_utf8_lossy(&lli_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&lli_out.stdout), "144\n");

    let _ = std::fs::remove_dir_all(&dir);
}
