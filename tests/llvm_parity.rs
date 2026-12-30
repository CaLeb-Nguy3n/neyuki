//! Runs small programs on the register VM and through the LLVM backend, and
//! checks that both print the same thing. Every case runs twice under LLVM:
//!
//! - built-in runtime: `neyuki emit-llvm`, checked with `opt -passes=verify`
//!   and run with `lli`;
//! - external runtime: `neyuki emit-llvm --runtime=extern` (verified too)
//!   and `neyuki build --native`, which links with `crates/nyk_rt`, built
//!   here once with cargo.
//!
//! The executable runs twice, the second time with `NEYUKI_GC_STRESS=1`, which
//! collects garbage wherever the runtime may: a value the collector does not
//! see is freed under the program, and the two runs differ.
//!
//! The LLVM tools are found in `NEYUKI_LLVM_BIN` if set, else on `PATH`, and
//! clang as `neyuki build --native` finds it (`NEYUKI_CLANG` or `clang`).
//! Without them the tests skip, unless `NEYUKI_REQUIRE_LLVM=1` (as in CI)
//! makes a missing tool a failure.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// What a program should do under the LLVM backend.
enum Expect {
    /// Print what the VM prints and succeed or fail as it does.
    SameAsVm,
    /// Print exactly this and succeed. For the cases where the VM widens an
    /// integer to a bignum and the built-in runtime's 64-bit integers wrap
    /// instead.
    Output(&'static str),
    /// Fail like the VM does after printing the same output, with this in
    /// the error message of both.
    Error(&'static str),
}

/// Which LLVM runtime a case runs with.
#[derive(Clone, Copy, Debug)]
enum Mode {
    Builtin,
    Extern,
}

struct Run {
    stdout: String,
    stderr: String,
    success: bool,
}

impl From<Output> for Run {
    fn from(out: Output) -> Self {
        Run {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            success: out.status.success(),
        }
    }
}

fn require_llvm() -> bool {
    std::env::var_os("NEYUKI_REQUIRE_LLVM").is_some_and(|v| v == "1")
}

/// `path` when `path --version` runs, else `None` (after saying so) unless
/// the tools are required.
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

/// The LLVM tool `name`.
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

/// `libnyk_rt.a`, built once per test run into Cargo's temporary directory
/// for integration tests.
fn nyk_rt() -> &'static Path {
    static LIB: OnceLock<PathBuf> = OnceLock::new();
    LIB.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nyk_rt");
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
    })
}

/// A fresh scratch directory for one test case.
fn scratch_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "neyuki-llvm-parity-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        name
    ));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn neyuki() -> Command {
    Command::new(env!("CARGO_BIN_EXE_neyuki"))
}

/// Emits `script` as LLVM IR for `mode`, checks it with `opt -passes=verify`
/// and returns the `.ll` path.
fn emit_verified(dir: &Path, script: &Path, opt: &Path, mode: Mode) -> PathBuf {
    let ll = dir.join(format!("{:?}.ll", mode));
    let mut cmd = neyuki();
    cmd.arg("emit-llvm");
    if let Mode::Extern = mode {
        cmd.arg("--runtime=extern");
    }
    let emit = cmd
        .arg(script)
        .arg(&ll)
        .output()
        .expect("run neyuki emit-llvm");
    assert!(
        emit.status.success(),
        "emit-llvm failed: {}",
        String::from_utf8_lossy(&emit.stderr)
    );
    let verify = Command::new(opt)
        .args(["-passes=verify", "-disable-output"])
        .arg(&ll)
        .output()
        .expect("run opt");
    assert!(
        verify.status.success(),
        "emitted IR does not verify:\n{}\n--- IR ---\n{}",
        String::from_utf8_lossy(&verify.stderr),
        std::fs::read_to_string(&ll).unwrap_or_default()
    );
    ll
}

/// Runs `script` under LLVM in `mode`: the IR with `lli`, or the executable
/// that `neyuki build --native` makes.
fn run_llvm(dir: &Path, script: &Path, opt: &Path, mode: Mode) -> Option<Run> {
    let ll = emit_verified(dir, script, opt, mode);
    match mode {
        Mode::Builtin => {
            let lli = llvm_tool("lli")?;
            Some(Command::new(lli).arg(&ll).output().expect("run lli").into())
        }
        Mode::Extern => {
            let clang = clang()?;
            let exe = dir.join(if cfg!(windows) { "app.exe" } else { "app" });
            let build = neyuki()
                .args(["build", "--native"])
                .arg(script)
                .arg("-o")
                .arg(&exe)
                .env("NEYUKI_CLANG", clang)
                .env("NEYUKI_RT_LIB", nyk_rt())
                .output()
                .expect("run neyuki build --native");
            assert!(
                build.status.success(),
                "build --native failed: {}",
                String::from_utf8_lossy(&build.stderr)
            );
            let run = |stress: &str| -> Run {
                Command::new(&exe)
                    .env("NEYUKI_GC_STRESS", stress)
                    .output()
                    .expect("run executable")
                    .into()
            };
            let (plain, stressed) = (run("0"), run("1"));
            assert_eq!(
                (&plain.stdout, &plain.stderr, plain.success),
                (&stressed.stdout, &stressed.stderr, stressed.success),
                "collecting at every safepoint changed what {} does",
                script.display()
            );
            Some(plain)
        }
    }
}

/// Checks `src` against `expect` with both runtimes.
fn check_case(name: &str, src: &str, expect: Expect) {
    check_modes(name, src, &expect, &[Mode::Builtin, Mode::Extern]);
}

/// Checks `src` against `expect` with the external runtime only, for what
/// the built-in stubs cannot do (such as calling a builtin of the runtime).
fn check_extern_case(name: &str, src: &str, expect: Expect) {
    check_modes(name, src, &expect, &[Mode::Extern]);
}

fn check_modes(name: &str, src: &str, expect: &Expect, modes: &[Mode]) {
    check_files(name, &[(&format!("{}.nyk", name), src)], expect, modes);
}

/// Checks a project of several files, the first of which is the entry
/// script, which the VM runs and `neyuki build --native` is given the
/// directory of (so `main.nyk` when there is no `neyuki.toml` among them).
/// A single file is built as a script.
fn check_files(name: &str, files: &[(&str, &str)], expect: &Expect, modes: &[Mode]) {
    let Some(opt) = llvm_tool("opt") else {
        return;
    };
    let dir = scratch_dir(name);
    let mut src = String::new();
    for (file, text) in files {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
        std::fs::write(&path, text).expect("write file");
        src.push_str(&format!("-- {}\n{}\n", file, text));
    }
    let entry = files
        .iter()
        .map(|(file, _)| *file)
        .find(|file| *file != "neyuki.toml")
        .expect("an entry script");
    let script = dir.join(entry);
    let input = if files.len() == 1 {
        script.clone()
    } else {
        dir.clone()
    };
    let vm: Run = neyuki().arg(&script).output().expect("run vm").into();

    for &mode in modes {
        let Some(native) = run_llvm(&dir, &input, &opt, mode) else {
            continue;
        };
        let context = format!(
            "case `{}` ({:?} runtime):\n{}\n--- vm stdout ---\n{}--- vm stderr ---\n{}\
             --- llvm stdout ---\n{}--- llvm stderr ---\n{}",
            name, mode, src, vm.stdout, vm.stderr, native.stdout, native.stderr
        );
        match expect {
            Expect::SameAsVm => {
                assert_eq!(
                    vm.success, native.success,
                    "exit status differs, {}",
                    context
                );
                assert_eq!(vm.stdout, native.stdout, "output differs, {}", context);
            }
            Expect::Output(out) => {
                assert!(native.success, "llvm run failed, {}", context);
                assert_eq!(native.stdout, *out, "unexpected output, {}", context);
            }
            Expect::Error(msg) => {
                assert!(
                    !vm.success && !native.success,
                    "expected failure, {}",
                    context
                );
                assert_eq!(vm.stdout, native.stdout, "output differs, {}", context);
                assert!(
                    vm.stderr.contains(msg),
                    "vm error lacks `{}`, {}",
                    msg,
                    context
                );
                assert!(
                    native.stderr.contains(&format!("runtime error: {}", msg)),
                    "llvm error lacks `{}`, {}",
                    msg,
                    context
                );
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compound_assignment_evaluates_its_target_once() {
    check_extern_case(
        "compound_assign_once",
        r#"
local n = 0
local function i() n += 1; return n end
local t = {10, 20, 30}
t[i()] += 5
print(t[1], t[2], t[3], n)

local calls = 0
local box = {hp = 100, list = {1, 2, 3}}
local function get() calls += 1; return box end
get().hp -= 10
get().hp *= 2
get().list[2] += 40
print(box.hp, box.list[2], calls)

calls = 0
get().hp //= 3
get().hp %= 7
print(box.hp, calls)

local m = 0
local function f() m += 1; return 1 end
local a = {b = {{c = 1}, {c = 2}}}
a.b[f()].c += 1
print(a.b[1].c, a.b[2].c, m)

local s = 0
local function k() s += 1; return "x" end
local d = {}
d[k()] ??= 5
d[k()] ??= 9
print(d.x, s)

local r = 0
local function rhs() r += 1; return 7 end
local e = {v = 1}
e.v ??= rhs()
local ee = {}
ee.v ??= rhs()
print(e.v, ee.v, r)

local c3 = 0
local function key() c3 += 1; return "s" end
local str = {s = "a"}
str[key()] ..= "b"
print(str.s, c3)
"#,
        Expect::Output("15\t20\t30\t1\n180\t42\t3\n4\t2\n2\t2\t1\n5\t2\n1\t7\t1\nab\t1\n"),
    );
}

// Operands come in through function parameters where the MIR folder would
// otherwise compute the result at compile time, so the runtime helpers run.

#[test]
fn floor_division_and_modulo() {
    check_case(
        "floor_div_mod",
        "\
local function idiv(a, b) return a // b end
local function mod(a, b) return a % b end
local a = idiv(-5, 3)
local b = mod(-5, 3)
local c = mod(5, -3)
local d = idiv(5, -3)
local e = idiv(7, 2)
local f = mod(-6, 3)
print(a, b, c, d, e, f)
a = idiv(5.5, 2)
b = mod(5.5, 2)
c = idiv(-5.5, 2)
d = mod(-5.5, 2)
e = mod(5.5, -2)
print(a, b, c, d, e)
print(-5 // 3, -5 % 3, 5 % -3, 5.5 // 2, 5.5 % 2)
",
        Expect::SameAsVm,
    );
}

#[test]
fn integer_division_by_zero_is_an_error() {
    check_case(
        "idiv_zero",
        "local function idiv(a, b) return a // b end\nprint(\"before\")\nlocal q = idiv(1, 0)\nprint(q)\n",
        Expect::Error("division by zero"),
    );
    check_case(
        "mod_zero",
        "local function mod(a, b) return a % b end\nlocal r = mod(1, 0)\nprint(r)\n",
        Expect::Error("modulo by zero"),
    );
    // The VM rejects a zero divisor for `//` and `%` whatever the types.
    check_case(
        "float_idiv_zero",
        "local function idiv(a, b) return a // b end\nlocal q = idiv(1.5, 0)\nprint(q)\n",
        Expect::Error("division by zero"),
    );
}

#[test]
fn float_division_by_zero_follows_ieee() {
    check_case(
        "float_div_zero",
        "local function div(a, b) return a / b end\nlocal p = div(1, 0)\nlocal n = div(-1, 0)\nprint(p, n)\n",
        Expect::SameAsVm,
    );
}

#[test]
fn int64_min_divided_by_minus_one() {
    // The bignum 9223372036854775808, which wraps without libnyk_rt.
    let src = "\
local function idiv(a, b) return a // b end
local function mod(a, b) return a % b end
local m = -9223372036854775807 - 1
local q = idiv(m, -1)
local r = mod(m, -1)
print(q, r)
print(m // -1, m % -1)
";
    check_extern_case("int64_min_div", src, Expect::SameAsVm);
    check_modes(
        "int64_min_div_builtin",
        src,
        &Expect::Output("-9223372036854775808\t0\n-9223372036854775808\t0\n"),
        &[Mode::Builtin],
    );
}

#[test]
fn shifts_by_large_and_negative_counts() {
    check_case(
        "shifts_vm",
        "\
local function shl(a, b) return a << b end
local function shr(a, b) return a >> b end
local function lshl(a, b) return a <<< b end
local function lshr(a, b) return a >>> b end
local a = shr(1, 64)
local b = shr(-1, 64)
local c = shr(-8, 100)
local d = lshr(1, 64)
local e = lshr(-1, 64)
local f = lshl(1, 64)
print(a, b, c, d, e, f)
a = shl(1, -1)
b = shr(8, -1)
c = shr(-8, -1)
d = shl(-8, -1)
e = lshl(1, -1)
f = lshr(8, -1)
print(a, b, c, d, e, f)
a = shl(3, 4)
b = shr(-16, 2)
c = lshr(-8, 1)
d = shl(1.9, 2)
print(a, b, c, d)
",
        Expect::SameAsVm,
    );
    // `1 << 64` is a bignum; without libnyk_rt, a 64-bit shift gives 0.
    let src = "local function shl(a, b) return a << b end\nlocal a = shl(1, 64)\nlocal b = shl(1, 100)\nprint(a, b)\n";
    check_extern_case("shl_64", src, Expect::SameAsVm);
    check_modes(
        "shl_64_builtin",
        src,
        &Expect::Output("0\t0\n"),
        &[Mode::Builtin],
    );
}

#[test]
fn bitwise_operands_must_be_numbers() {
    check_case(
        "bitwise_floats",
        "\
local function band(a, b) return a & b end
local function bor(a, b) return a | b end
local function bnot(a) return ~a end
local a = band(1.5, 1)
local b = band(2.0, 1)
local c = bor(3, 4.0)
local d = band(-1.5, 7)
local e = bnot(1.5)
print(a, b, c, d, e)
",
        Expect::SameAsVm,
    );
    check_case(
        "bitwise_string",
        "local function band(a, b) return a & b end\nlocal r = band(\"a\", 1)\nprint(r)\n",
        Expect::Error("expected integer"),
    );
    check_case(
        "shift_string",
        "local function shl(a, b) return a << b end\nlocal r = shl(1, \"x\")\nprint(r)\n",
        Expect::Error("expected integer"),
    );
}

#[test]
fn arithmetic_type_errors_and_power() {
    check_case(
        "pow",
        "\
local function pow(a, b) return a ^ b end
local a = pow(2, 10)
local b = pow(2, -1)
local c = pow(3, 0)
local d = pow(-2, 3)
print(a, b, c, d)
",
        Expect::SameAsVm,
    );
    check_case(
        "add_string",
        "local function add(a, b) return a + b end\nlocal r = add(\"10\", 1)\nprint(r)\n",
        Expect::Error("expected number"),
    );
    check_case(
        "neg_string",
        "local function neg(a) return -a end\nlocal r = neg(\"a\")\nprint(r)\n",
        Expect::Error("unary minus expects a number"),
    );
}

/// Every `.nyk` file under `dir`, recursively.
fn nyk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            nyk_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "nyk") {
            out.push(path);
        }
    }
}

#[test]
fn every_test_and_example_emits_valid_ir() {
    let Some(opt) = llvm_tool("opt") else {
        return;
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    nyk_files(&root.join("tests"), &mut files);
    nyk_files(&root.join("examples"), &mut files);
    // The fixtures are modules for other tests to require, not scripts: they
    // name each other relative to the script that requires them.
    files.retain(|file| !file.components().any(|c| c.as_os_str() == "fixtures"));
    files.sort();
    assert!(!files.is_empty(), "no .nyk files found");
    let dir = scratch_dir("all");
    for script in &files {
        emit_verified(&dir, script, &opt, Mode::Builtin);
        emit_verified(&dir, script, &opt, Mode::Extern);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn numbers_compare_by_value() {
    check_case(
        "number_eq",
        "\
local function div(a, b) return a / b end
local nan = div(0, 0)
local one = 1
local onef = div(2, 2)
local big = 9007199254740993
local bigf = 9007199254740992.0
print(one == 1.0, 1 == 1.0, one == onef, one ~= onef, one == 1.5)
print(nan == nan, nan ~= nan, 0.0 == -0.0, big == bigf, big - 1 == bigf)
print(1 < 1.5, 2 <= 2.0, 2.5 > 2, one >= onef)
",
        Expect::SameAsVm,
    );
}

#[test]
fn strings_compare_by_content() {
    check_case(
        "string_eq",
        "\
local function id(x) return x end
local n = id(1)
local a = \"x\" .. n
local b = \"x\" .. \"1\"
local c = id(\"x1\")
print(a == b, a == c, a == \"x1\", a ~= b, a == \"x2\", a, b)
print(\"a\" < \"b\", \"b\" <= \"a\", \"ab\" < \"abc\", \"B\" < \"a\", \"\" < \"a\", a <= b, a < b)
print(\"1\" == 1, true == 1, nil == false)
",
        Expect::SameAsVm,
    );
}

#[test]
fn optional_chaining_matches_the_vm() {
    check_extern_case(
        "optional_chaining",
        "\
local calls = 0
local function bump(v)
  calls = calls + 1
  return v
end
local user = { name = \"ann\", address = { city = \"Oslo\" }, tags = { \"a\", \"b\" } }
function user:greet(who) return \"hi \" .. who .. \" from \" .. self.name end
local none = nil
print(user?.name, user?.address.city, user?.tags[2], user?.[\"name\"])
print(user?:greet(\"bo\"), user?.address?.city)
print(none?.name, none?.address.city, none?.[1], none?:greet(\"x\"))
print(user?.missing?.deeper, user?.missing?:greet(\"x\"))
print(none?:greet(bump(\"x\")), none?.[bump(1)], calls)
print(user?:greet(bump(\"zed\")), calls)
print(bump(user)?.name, calls)
print(bump(nil)?.name, calls)
print(none?.name ?? \"anon\")
",
        Expect::SameAsVm,
    );
}

#[test]
fn destructuring_declarations_match_the_vm() {
    check_extern_case(
        "destructuring",
        "\
local function make() return { a = 1, b = 2, c = false } end
local { a, b as bee, c = true, d = 4 } = make()
print(a, bee, c, d)
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "destructure_nil",
        "\
local function nothing() return nil end
local { a } = nothing()
print(a)
",
        Expect::Error("cannot destructure nil"),
    );
}

#[test]
fn destructured_parameters_and_loops_match_the_vm() {
    check_extern_case(
        "destructuring_params_for",
        "\
local function area({ w, h = 2 }, { scale as s = 1 })
    return w * h * s
end
print(area({ w = 3 }, {}), area({ w = 3, h = 5 }, { scale = 2 }))
local add = function({ a }, { b }) return a + b end
print(add({ a = 1 }, { b = 2 }))
local points = { { x = 1, y = 2 }, { x = 3, y = 4 } }
for i, { x, y as why } in ipairs(points) do
    print(i, x, why)
end
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "destructure_nil_param",
        "\
local function f({ a }) return a end
print(f(nil))
",
        Expect::Error("cannot destructure nil"),
    );
}

#[test]
fn tables_and_functions_compare_by_identity() {
    check_case(
        "identity_eq",
        "\
local t = {}
local u = {}
local function f() end
local function g() end
local h = f
print(t == t, t == u, t ~= u, f == h, f == g)
",
        Expect::SameAsVm,
    );
}

#[test]
fn ordering_mixed_types_is_an_error() {
    check_case(
        "string_lt_number",
        "local function lt(a, b) return a < b end\nlocal r = lt(\"a\", 1)\nprint(r)\n",
        Expect::Error("expected number"),
    );
    check_case(
        "table_lt_table",
        "local function le(a, b) return a <= b end\nlocal r = le({}, {})\nprint(r)\n",
        Expect::Error("expected number"),
    );
}

#[test]
fn calls_pass_their_arguments() {
    check_case(
        "spread_calls",
        "\
local function add3(a, b, c) return a + b + c end
local function twice(f, x) return f(f(x, 1, 1), 1, 1) end
local function wrap(f, a, b, c) return f(a, b, c) end
print(add3(1, 2, 3))
print(\"sum\", wrap(add3, 10, 20, 30), twice(add3, 0))
local t = { add3(1, 1, 1) }
",
        Expect::SameAsVm,
    );
    check_case(
        "generic_for",
        "\
-- Called as upto3(state, ctrl), with ctrl the previous value (nil at first).
local function upto3(_, i)
  if i == nil then
    i = 0
  end
  if i < 3 then
    return i + 1
  end
  return nil
end
for i in upto3 do
  print(\"i\", i)
end
",
        Expect::SameAsVm,
    );
}

#[test]
fn dynamic_calls_reach_runtime_builtins() {
    // `select` is a builtin of nyk_rt, called through __nyk_call_dyn with
    // all of its arguments; the built-in stubs have no builtins.
    check_extern_case(
        "call_dyn_select",
        "\
local x = select(3, 10, 20, 30)
local y = select(-1, \"a\", \"b\")
local n = select(\"#\", 1, 2, 3)
print(x, y, n)
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "call_nil",
        "local function call(f) return f(1, 2, 3) end\nlocal r = call(nil)\nprint(r)\n",
        Expect::Error("attempted to call non-function (nil)"),
    );
}

#[test]
fn length_of_strings() {
    check_case(
        "len",
        "local function id(x) return x end\nlocal s = id(\"abc\") .. id(\"de\")\nprint(#s, #\"\")\n",
        Expect::SameAsVm,
    );
    check_case(
        "len_number",
        "local function len(x) return #x end\nlocal n = len(5)\nprint(n)\n",
        Expect::Error("len expects string, table or buffer"),
    );
}

#[test]
fn emitted_module_targets_the_host() {
    let (Some(clang), Some(opt)) = (clang(), llvm_tool("opt")) else {
        return;
    };
    let dir = scratch_dir("target");
    let script = dir.join("t.nyk");
    std::fs::write(&script, "print(1)\n").expect("write script");
    let ll = emit_verified(&dir, &script, &opt, Mode::Builtin);
    let ir = std::fs::read_to_string(&ll).expect("read IR");
    assert!(ir.contains("\ntarget triple = \""), "{}", ir);
    assert!(ir.contains("\ntarget datalayout = \""), "{}", ir);
    // clang compiles it as it is, without overriding the module's triple.
    let out = Command::new(clang)
        .arg("-c")
        .arg(&ll)
        .arg("-o")
        .arg(dir.join("t.o"))
        .output()
        .expect("run clang");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{}", stderr);
    assert!(
        !stderr.contains("overriding the module target triple"),
        "{}",
        stderr
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn recursive_closures() {
    check_case(
        "recursive_closure",
        "\
local base = 100
local function fact(n)
  if n <= 1 then
    return 1
  end
  return n * fact(n - 1)
end
local function sum(n)
  if n == 0 then
    return base
  end
  return n + sum(n - 1)
end
local f = fact(10)
local s = sum(3)
print(f, s)
",
        Expect::SameAsVm,
    );
}

#[test]
fn closures_capture_their_own_variables() {
    check_case(
        "closure_instances",
        "\
local function counter()
  local n = 0
  return function()
    n = n + 1
    return n
  end
end
local function adder(k)
  return function(x) return x + k end
end
local a = counter()
local b = counter()
local x = a()
local y = a()
local z = b()
local add1 = adder(1)
local add10 = adder(10)
local p = add1(5)
local q = add10(5)
print(x, y, z, p, q)
",
        Expect::SameAsVm,
    );
}

#[test]
fn closures_share_variables_with_their_parent() {
    check_case(
        "closure_sharing",
        "\
local v = 1
local function get() return v end
local function set(x) v = x end
v = 2
local a = get()
set(3)
local b = get()
print(a, b, v)
-- Each loop iteration has its own `i`.
local f1 = nil
local f2 = nil
for i = 1, 2 do
  local function cur() return i end
  if i == 1 then
    f1 = cur
  else
    f2 = cur
  end
end
local c = f1()
local d = f2()
print(c, d)
-- A variable two functions out reaches the inner one through the middle one.
local function outer()
  local hits = 0
  local function middle()
    local function inner()
      hits = hits + 1
      return hits
    end
    return inner
  end
  local g = middle()
  g()
  g()
  return hits
end
local h = outer()
print(h)
",
        Expect::SameAsVm,
    );
}

// Tables are real only with the external runtime (`nyk_rt`); the built-in
// runtime keeps stubs for them, so these cases run against the native
// build only (see docs/runtime.md).

#[test]
fn table_constructors_and_access() {
    check_extern_case(
        "table_ctor",
        "\
local arr = {10, 20, 30}
local rec = {x = 1, y = \"two\", [5] = true}
local mixed = {1, 2, name = \"m\", 3, [\"k k\"] = 4}
print(arr[1], arr[3], arr[4], #arr)
print(rec.x, rec.y, rec[5], rec.z, #rec)
print(mixed[1], mixed[3], mixed.name, mixed[\"k k\"], #mixed)
local e = {}
print(#e, e[1], e.a)
",
        Expect::SameAsVm,
    );
}

#[test]
fn table_assignment_overwrite_and_nil() {
    check_extern_case(
        "table_set",
        "\
local t = {}
t.a = 1
t[\"b\"] = 2
t[1] = \"one\"
t.a = t.a + 10
print(t.a, t.b, t[1], #t)
t.b = nil
t[1] = nil
print(t.b, t[1], #t)
local k = \"dyn\" .. \"amic\"
t[k] = 3
print(t.dynamic, t[k])
t.a = false
print(t.a, t.a == false)
",
        Expect::SameAsVm,
    );
}

#[test]
fn table_length_and_append() {
    check_extern_case(
        "table_len",
        "\
local t = {}
for i = 1, 10 do
  t[#t + 1] = i * i
end
print(#t, t[10])
t[#t] = nil
print(#t)
local g = {}
g[1] = 1
g[3] = 3
print(#g)
g[2] = 2
print(#g)
g[2] = nil
print(#g)
local h = {1, nil, 3}
print(#h, h[2], h[3])
local n = {1, 2, nil}
print(#n)
local big = {}
big[100] = 1
print(#big, big[100])
",
        Expect::SameAsVm,
    );
}

#[test]
fn table_integer_and_float_keys_are_the_same() {
    check_extern_case(
        "table_float_keys",
        "\
local t = {}
t[1.0] = \"a\"
t[2] = \"b\"
t[2.5] = \"c\"
t[-0.0] = \"zero\"
print(t[1], t[2.0], t[2.5], t[0], t[0.0], #t)
local u = {[1.0] = \"x\", [2.0] = \"y\"}
print(#u, u[1], u[2])
t[1] = nil
print(t[1.0], #t)
",
        Expect::SameAsVm,
    );
}

#[test]
fn nested_tables_and_tables_as_keys() {
    check_extern_case(
        "table_nested",
        "\
local cfg = {win = {w = 640, h = 480, pos = {1, 2}}, list = {{1}, {2, 3}}}
print(cfg.win.w, cfg.win.pos[2], cfg.list[2][2], #cfg.list[2])
cfg.win.pos[2] = 20
cfg.win.title = \"hi\"
print(cfg.win.pos[2], cfg.win.title)
local key1 = {}
local key2 = {}
local m = {}
m[key1] = \"first\"
m[key2] = \"second\"
print(m[key1], m[key2], m[{}])
local function f() end
m[f] = \"fn\"
m[true] = \"yes\"
print(m[f], m[true], m[false])
local holder = {f = f, t = key1}
print(holder.f == f, holder.t == key1, holder.t == key2)
",
        Expect::SameAsVm,
    );
}

#[test]
fn table_identity_and_sharing() {
    check_extern_case(
        "table_identity",
        "\
local function bump(t) t.n = (t.n or 0) + 1 end
local a = {}
local b = a
bump(a)
bump(b)
print(a.n, b.n, a == b, a == {}, {} == {})
local function make() return {id = 1} end
local x, y = make(), make()
print(x == y, x.id == y.id)
",
        Expect::SameAsVm,
    );
}

#[test]
fn table_holds_functions_and_methods() {
    check_extern_case(
        "table_functions",
        "\
local counter = {n = 0}
function counter.inc(self) self.n = self.n + 1 return self.n end
counter.add = function(self, k) self.n = self.n + k return self.n end
print(counter.inc(counter), counter.add(counter, 5))
print(counter:inc(), counter:add(10))
local ops = {function(a) return a + 1 end, function(a) return a * 2 end}
print(ops[1](5), ops[2](5), #ops)
",
        Expect::SameAsVm,
    );
}

#[test]
fn table_errors_match_the_vm() {
    check_extern_case(
        "table_nil_key",
        "local function set(t, k) t[k] = 1 end\nlocal t = {}\nset(t, nil)\nprint(1)\n",
        Expect::Error("table index is nil"),
    );
    check_extern_case(
        "table_nan_key",
        "local function set(t, k) t[k] = 1 end\nlocal t = {}\nset(t, 0 / 0)\nprint(1)\n",
        Expect::Error("table index is NaN"),
    );
    check_extern_case(
        "table_index_nil",
        "local function get(t) return t.x end\nlocal r = get(nil)\nprint(r)\n",
        Expect::Error("attempted to index a nil value"),
    );
    check_extern_case(
        "table_index_number",
        "local function get(t) return t[1] end\nlocal r = get(5)\nprint(r)\n",
        Expect::Error("attempted to index a number value"),
    );
    check_extern_case(
        "table_set_on_nil",
        "local function set(t) t.x = 1 end\nset(nil)\nprint(1)\n",
        Expect::Error("attempted to set a field on a nil value"),
    );
    // Reading a nil or NaN key is not an error.
    check_extern_case(
        "table_read_bad_keys",
        "local function get(t, k) return t[k] end\nlocal t = {1}\nprint(get(t, nil), get(t, 0 / 0))\n",
        Expect::SameAsVm,
    );
}

// Multiple values. Everything here but `select` and tables works with both
// runtimes, because it needs nothing from the runtime but the return area.

#[test]
fn multiple_results_are_padded_and_truncated() {
    check_case(
        "multi_results",
        "\
local function two() return 1, 2 end
local function three() return 1, 2, 3 end
local a, b, c = two()
print(a, b, c)
local d, e = three()
print(d, e)
-- Only the last expression of a list expands; the others give one value.
local f, g, h = three(), 10
print(f, g, h)
local i, j = (three())
print(i, j)
local k, l, m, n = 0, three()
print(k, l, m, n)
-- A call in parentheses gives exactly one value.
print((two()))
print((two()), (three()))
print(two(), (two()))
",
        Expect::SameAsVm,
    );
}

#[test]
fn a_call_spreads_into_the_arguments_of_another() {
    check_case(
        "spread_args",
        "\
local function two() return 1, 2 end
local function three() return 1, 2, 3 end
local function sum3(a, b, c) return a + b + c end
local function show(...) print(...) end
print(two())
print(0, three())
print(three(), 0)
print(two(), two())
print(sum3(three()))
print(sum3(0, two()))
show(three())
show(0, two())
show()
local function id(...) return ... end
print(id(id(id(1, 2, 3))))
print(id(two(), id(three())))
",
        Expect::SameAsVm,
    );
}

#[test]
fn missing_arguments_are_nil_and_extra_ones_are_dropped() {
    check_case(
        "arg_padding",
        "\
local function pad(a, b, c) return a, b, c end
local function none() end
print(pad())
print(pad(1))
print(pad(1, 2))
print(pad(1, 2, 3, 4, 5))
local function wrap(f, ...) return f(...) end
print(wrap(pad))
print(wrap(pad, 1, 2, 3, 4))
-- A function without a `return` gives one nil, as does a bare `return`.
local function bare() return end
print(none())
print(bare())
local x = none()
print(x)
",
        Expect::SameAsVm,
    );
}

#[test]
fn varargs_are_read_and_passed_on() {
    check_case(
        "varargs",
        "\
local function va(...) return ... end
local function first(...)
  local a = ...
  return a
end
local function two(...)
  local a, b = ...
  return a, b
end
local function mid(a, ...) return a, ... end
local function pass(...) return va(...) end
local function deep(...) return pass(pass(pass(...))) end
local function drop(a, b, ...) return ... end
print(va())
print(va(1, 2, 3))
print(first(7, 8, 9), first())
print(two(5), two(5, 6, 7))
print(mid(1), mid(1, 2, 3))
print(deep(4, 5, 6))
print(drop(1, 2, 3, 4), drop(1), drop())
-- nils in the middle and at the end are values.
print(va(nil, 2, nil))
print(va(nil, nil))
print(deep(nil, nil, nil))
-- The vararg values are copied at the call, so the callee may call on.
local function relay(f, ...) return f(...) end
print(relay(va, 1, 2), relay(relay, va, 3, 4))
",
        Expect::SameAsVm,
    );
}

#[test]
fn varargs_and_results_in_closures() {
    check_case(
        "varargs_closures",
        "\
local function va(...) return ... end
local function make(...)
  local a, b = ...
  -- The closure has its own `...`; it cannot see the enclosing one.
  return function(...) return a, b, ... end
end
local f = make(1, 2, 3)
print(f())
print(f(9, 8))
local function counter(first, ...)
  local n = first
  return function(...)
    n = n + 1
    return n, ...
  end
end
local c = counter(10)
print(c())
print(c(\"x\", \"y\"))
print(c(va(1, 2)))
local function pair() return 3, 4 end
local g = function() return pair() end
print(g())
print((g()))
",
        Expect::SameAsVm,
    );
}

#[test]
fn many_values_grow_the_return_area() {
    check_case(
        "many_values",
        "\
-- Prepends one value per call, so the last returns 60 values.
local function count(n, ...)
  if n == 0 then
    return ...
  end
  return count(n - 1, n, ...)
end
print(count(60))
local function last(...)
  local a, b, c = ...
  return c
end
print(last(count(60)))
local function more(...) return ..., 61, 62 end
print(more(count(3)))
print(count(0))
",
        Expect::SameAsVm,
    );
}

#[test]
fn generic_for_takes_several_values_per_step() {
    check_case(
        "generic_for_pairs",
        "\
local function upto(limit)
  local i = 0
  return function()
    i = i + 1
    if i <= limit then
      return i, i * i, \"v\"
    end
  end
end
for i, sq in upto(3) do
  print(i, sq)
end
for i in upto(2) do
  print(i)
end
",
        Expect::SameAsVm,
    );
}

#[test]
fn numeric_for_limit_and_step_can_be_calls() {
    // Evaluating the limit or the step takes temporaries, so the loop's own
    // locals do not follow each other.
    check_case(
        "for_call_limit",
        "\
local function second(a, b) return b end
local function lim(...) return ... end
for i = 1, second(0, 3) do
  print(i)
end
for i = second(0, 10), 1, -second(0, 4) do
  print(i)
end
for i = 1, lim(2) do
  print(i)
end
",
        Expect::SameAsVm,
    );
}

#[test]
fn method_calls_spread_too() {
    check_extern_case(
        "method_multi",
        "\
local obj = {}
function obj.pair(self, a) return a, a + 1 end
function obj.many(self, ...) return ... end
print(obj:pair(1))
print(obj:many(1, 2, 3))
print(obj.pair(obj, 5), obj:pair(5))
local a, b = obj:pair(7)
print(a, b)
",
        Expect::SameAsVm,
    );
}

#[test]
fn select_counts_and_slices_real_varargs() {
    check_extern_case(
        "select_varargs",
        "\
local function va(...) return ... end
local function count(...) return select(\"#\", ...) end
local function from(n, ...) return select(n, ...) end
print(count(), count(nil), count(nil, nil), count(1, 2, 3))
print(count(va()), count(va(1, 2)), count(va(1, 2), 3), count(3, va(1, 2)))
print(from(1, \"a\", \"b\", \"c\"))
print(from(2, \"a\", \"b\", \"c\"))
print(from(3, \"a\", \"b\", \"c\"))
print(from(4, \"a\", \"b\", \"c\"))
print(from(-1, \"a\", \"b\", \"c\"))
print(from(-3, \"a\", \"b\", \"c\"))
print((from(2, \"a\", \"b\", \"c\")))
print(count(from(2, 1, 2, 3)))
print(select(\"#\"))
-- A tail of the values spreads on like any other results.
local function tail(...) return select(2, ...) end
print(tail(1, 2, 3))
print(tail(1))
print(count(tail(1, 2, 3, 4)))
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "select_loop",
        "\
local function sum(...)
  local total = 0
  for i = 1, select(\"#\", ...) do
    local v = select(i, ...)
    total = total + v
  end
  return total
end
print(sum(), sum(1), sum(1, 2, 3, 4))
",
        Expect::SameAsVm,
    );
}

#[test]
fn select_errors_match_the_vm() {
    check_extern_case(
        "select_zero",
        "print(\"before\")\nlocal function f(n, ...) return select(n, ...) end\nprint(f(0, 1))\n",
        Expect::Error("select expects '#' or an index within range"),
    );
    check_extern_case(
        "select_too_negative",
        "local function f(n, ...) return select(n, ...) end\nprint(f(-3, 1, 2))\n",
        Expect::Error("select expects '#' or an index within range"),
    );
    check_extern_case(
        "select_float",
        "local function f(n, ...) return select(n, ...) end\nprint(f(2.0, 1, 2))\n",
        Expect::Error("select expects '#' or an index within range"),
    );
    check_extern_case(
        "select_string",
        "local function f(n, ...) return select(n, ...) end\nprint(f(\"x\", 1, 2))\n",
        Expect::Error("select expects '#' or an index within range"),
    );
    check_extern_case(
        "spread_call_nil",
        "local function two() return 1, 2 end\nlocal f = nil\nlocal function call(g) return g(two()) end\nprint(call(f))\n",
        Expect::Error("attempted to call non-function (nil)"),
    );
}

#[test]
fn varargs_and_results_fill_tables() {
    check_extern_case(
        "table_spread",
        "\
local function two() return 1, 2 end
local function va(...) return ... end
local function none() end
local function len(...) return #{...} end
print(#{two()}, #{two(), two()}, #{(two())}, #{0, two()})
print(len(), len(1), len(1, 2, 3), len(two()), len(two(), 5))
local t = {va(\"a\", \"b\", \"c\")}
print(t[1], t[2], t[3], t[4], #t)
-- A trailing nil from `...` is kept, like the VM does.
print(len(nil), len(1, nil), len(nil, nil))
local u = {none()}
print(#u, u[1])
local v = {x = 1, va(5, 6), y = 2}
print(v[1], v[2], v.x, v.y, #v)
local function pack(...) return {n = select(\"#\", ...), ...} end
local p = pack(1, nil, 3, nil)
print(p.n, p[1], p[2], p[3], p[4])
local function unpack(t, i, j)
  i = i or 1
  j = j or #t
  if i > j then return end
  return t[i], unpack(t, i + 1, j)
end
print(unpack({10, 20, 30}))
print(select(\"#\", unpack({})), select(\"#\", unpack({1, 2})))
",
        Expect::SameAsVm,
    );
}

#[test]
fn builtin_runtime_has_real_varargs_without_select() {
    // The built-in stubs have no builtins, so `select` is nil there; the
    // varargs themselves do not need the runtime.
    check_modes(
        "builtin_varargs",
        "\
local function va(...) return ... end
local function fourth(a, b, c, d) return d end
print(va(1, 2, 3), fourth(va(1, 2, 3, 4)))
",
        &Expect::SameAsVm,
        &[Mode::Builtin],
    );
}

#[test]
fn builtin_runtime_tables_are_distinct_stubs() {
    // Only identity works with the built-in stubs: no storage.
    check_modes(
        "builtin_table_stub",
        "local t = {}\nlocal u = {}\nprint(t == t, t == u, #t)\n",
        &Expect::SameAsVm,
        &[Mode::Builtin],
    );
}

// Projects of several files. They run with the external runtime only: the
// built-in one cannot load modules, nor does it have real tables.

#[test]
fn modules_nested_paths_directories_and_tables_of_functions() {
    check_files(
        "modules_basic",
        &[
            (
                "main.nyk",
                "\
local x = require(\"util/x\")
local lib = require(\"lib\")
print(x.add(2, 3), x.name, x.twice(x.add)(1, 2))
print(lib.greet(\"neyuki\"), lib.count())
print(lib.count())
",
            ),
            (
                "util/x.nyk",
                "\
local M = { name = \"x\" }
function M.add(a, b) return a + b end
function M.twice(f) return function(a, b) return f(f(a, b), b) end end
return M
",
            ),
            (
                "lib/init.nyk",
                "\
local calls = 0
local M = {}
function M.greet(who) return \"hello \" .. who end
function M.count() calls = calls + 1 return calls end
return M
",
            ),
        ],
        &Expect::SameAsVm,
        &[Mode::Extern],
    );
}

#[test]
fn modules_may_return_anything() {
    check_files(
        "modules_return_values",
        &[
            (
                "main.nyk",
                "\
print(require(\"number\"), require(\"text\"), require(\"nothing\"), require(\"flag\"))
print(require(\"fn\") == require(\"fn\"), require(\"fn\")(4))
local first = require(\"many\")
print(first)
",
            ),
            ("number.nyk", "return 12.5\n"),
            ("text.nyk", "return \"hi\"\n"),
            ("nothing.nyk", "local unused = 1\n"),
            ("flag.nyk", "return false\n"),
            ("fn.nyk", "return function(n) return n * n end\n"),
            ("many.nyk", "return 1, 2, 3\n"),
        ],
        &Expect::SameAsVm,
        &[Mode::Extern],
    );
}

#[test]
fn a_module_runs_once_whatever_its_spelling_and_in_order() {
    check_files(
        "modules_once_and_order",
        &[
            (
                "main.nyk",
                "\
print(\"main 1\")
local a = require(\"a\")
print(\"main 2\")
local again = require(\"./a.nyk\")
local dotted = require(\"sub.b\")
local b = require(\"sub/b\")
print(a == again, dotted == b, a.tag, b.tag)
print(\"main 3\")
",
            ),
            (
                "a.nyk",
                "\
print(\"a starts\")
local b = require(\"sub/b\")
print(\"a has\", b.tag)
return { tag = \"A\" }
",
            ),
            (
                "sub/b.nyk",
                "\
print(\"b runs\")
return { tag = \"B\" }
",
            ),
        ],
        &Expect::SameAsVm,
        &[Mode::Extern],
    );
}

#[test]
fn a_require_cycle_gets_an_empty_table_like_in_the_vm() {
    check_files(
        "modules_cycle",
        &[
            (
                "main.nyk",
                "\
local a = require(\"a\")
print(\"main\", a.name, a.seen_b)
print(require(\"b\").name, require(\"b\").saw_a_name)
",
            ),
            (
                "a.nyk",
                "\
print(\"a starts\")
local b = require(\"b\")
print(\"a sees b\", b.name)
return { name = \"a\", seen_b = b.name }
",
            ),
            (
                "b.nyk",
                "\
print(\"b starts\")
local a = require(\"a\")
print(\"b sees a\", a.name, a ~= nil)
return { name = \"b\", saw_a_name = a.name }
",
            ),
        ],
        &Expect::SameAsVm,
        &[Mode::Extern],
    );
}

#[test]
fn modules_with_the_same_names_do_not_clash() {
    check_files(
        "modules_same_names",
        &[
            (
                "main.nyk",
                "\
local function helper() return \"main\" end
local value = 1
local one = require(\"one\")
local two = require(\"two\")
print(helper(), value, one.call(), two.call(), one.next(), one.next(), two.next())
print(one.make()(), two.make()())
",
            ),
            (
                "one.nyk",
                "\
local function helper() return \"one\" end
local value = 10
local n = 0
local M = {}
function M.call() return helper() .. value end
function M.next() n = n + 1 return n end
function M.make() local v = \"made by one\" return function() return v end end
return M
",
            ),
            (
                "two.nyk",
                "\
local function helper() return \"two\" end
local value = 20
local n = 100
local M = {}
function M.call() return helper() .. value end
function M.next() n = n + 1 return n end
function M.make() local v = \"made by two\" return function() return v end end
return M
",
            ),
        ],
        &Expect::SameAsVm,
        &[Mode::Extern],
    );
}

#[test]
fn the_entry_comes_from_neyuki_toml_and_modules_from_its_directory() {
    check_files(
        "modules_manifest",
        &[
            (
                "neyuki.toml",
                "[package]\nname = \"game\"\nversion = \"0.1.0\"\nentry = \"start.nyk\"\n",
            ),
            (
                "start.nyk",
                "print(require(\"deep/er/mod\").path, require(\"deep/helper\"))\n",
            ),
            // Every require is relative to the entry script, not to the file
            // that makes it.
            (
                "deep/er/mod.nyk",
                "return { path = \"deep/er/mod via \" .. require(\"deep/helper\") }\n",
            ),
            ("deep/helper.nyk", "return \"helper\"\n"),
        ],
        &Expect::SameAsVm,
        &[Mode::Extern],
    );
}

#[test]
fn a_dynamic_require_loads_modules_the_project_names_elsewhere() {
    check_files(
        "modules_dynamic",
        &[
            (
                "main.nyk",
                "\
local function load(name) return require(name) end
local known = require(\"known\")
print(load(\"known\") == known, load(\"known\").tag)
",
            ),
            ("known.nyk", "return { tag = \"known\" }\n"),
        ],
        &Expect::SameAsVm,
        &[Mode::Extern],
    );
}

#[test]
fn a_require_built_from_a_constant_start_includes_the_files_under_it() {
    // Nothing names the scenes as constants: the build follows the
    // template's start (`scenes/`) and the runtime resolves the built names
    // the way the VM does, `.nyk`, `init.nyk` and dotted spellings included.
    check_files(
        "modules_dynamic_prefix",
        &[
            (
                "main.nyk",
                "\
local loaded = {}
for _, name in { \"intro\", \"world.nyk\", \"deep/boss\", \"menu\" } do
    local scene = require(`scenes/{name}`)
    loaded[#loaded + 1] = scene.name
end
print(table.concat(loaded, \" \"))
print(require(\"scenes.\" .. \"intro\") == require(`scenes/{\"intro\"}.nyk`))
local kind = \"lib\"
local helper = require(kind .. \"s/\" .. \"util\")
print(helper.twice(21))
",
            ),
            (
                "scenes/intro.nyk",
                "print(\"intro runs once\")\nreturn { name = \"intro\" }\n",
            ),
            ("scenes/world.nyk", "return { name = \"world\" }\n"),
            ("scenes/deep/boss.nyk", "return { name = \"boss\" }\n"),
            ("scenes/menu/init.nyk", "return { name = \"menu\" }\n"),
            (
                "libs/util.nyk",
                "return { twice = function(x) return x * 2 end }\n",
            ),
        ],
        &Expect::SameAsVm,
        &[Mode::Extern],
    );
}

#[test]
fn a_constant_start_with_no_files_or_a_broken_one_warns() {
    let files = [
        (
            "main.nyk",
            "\
local function load(name) return require(\"scenes/\" .. name) end
local function other(name) return require(\"nothing/\" .. name) end
print(load(\"good\").ok)
print(load(\"broken\"))
",
        ),
        ("scenes/good.nyk", "return { ok = true }\n"),
        ("scenes/broken.nyk", "return {{{\n"),
    ];
    let (dir, build) = neyuki_on_project(
        "modules_dynamic_prefix_warnings",
        &files,
        &["build", "--native", "--summary", "none"],
    );
    if clang().is_none() {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    assert!(build.success, "{}", build.stderr);
    assert!(
        build
            .stderr
            .contains("require(\"nothing/\" .. ...) matches no .nyk file"),
        "{}",
        build.stderr
    );
    assert!(
        build.stderr.contains("broken.nyk, which does not compile"),
        "{}",
        build.stderr
    );
    let run: Run = Command::new(dir.join("app"))
        .output()
        .expect("run executable")
        .into();
    assert_eq!(run.stdout.replace("\r\n", "\n"), "true\n");
    assert!(!run.success);
    assert!(
        run.stderr
            .contains("runtime error: cannot find module 'scenes/broken'"),
        "{}",
        run.stderr
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Builds `tests/fixtures/native/demo_ext.c` into the `@tester/demo` native
/// package of a project in `dir`, for the running target.
#[cfg(unix)]
fn demo_native_package(dir: &Path, clang: &Path) {
    let target = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    let pkg = dir.join("neyuki_packages/tester/demo");
    std::fs::create_dir_all(pkg.join("native")).expect("create package");
    let lib = if cfg!(target_os = "macos") {
        "libdemo.dylib"
    } else {
        "libdemo.so"
    };
    let out = Command::new(clang)
        .args(["-shared", "-fPIC", "-O1", "-o"])
        .arg(pkg.join("native").join(lib))
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/native/demo_ext.c"))
        .output()
        .expect("run clang");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::write(
        pkg.join("neyuki.toml"),
        format!(
            "[package]\nname = \"@tester/demo\"\nversion = \"0.1.0\"\n\n[native]\nabi = 2\n{} = \"native/{}\"\n",
            target, lib
        ),
    )
    .expect("write manifest");
}

#[cfg(unix)]
#[test]
fn native_packages_are_embedded_and_loaded() {
    let Some(clang) = clang() else {
        return;
    };
    if llvm_tool("opt").is_none() {
        return;
    }
    let dir = scratch_dir("native_package");
    demo_native_package(&dir, &clang);
    std::fs::write(
        dir.join("neyuki.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .expect("write manifest");
    std::fs::write(
        dir.join("main.nyk"),
        "\
local demo = require(\"@pkg/tester/demo/native\")
print(demo == require(\"@pkg/tester/demo\"), type(demo.greet), type(demo.close))
print(demo.greet(\"native\"))
print(demo.stats({ 3, 1.5, 4 }))
local doubled = demo.map({ 1, 2, 3 }, function(x) return x * 2 end)
print(#doubled, doubled[1], doubled[2], doubled[3])
local b = buffer.fromstring(\"abc\")
print(buffer.tostring(demo.reverse(b)), buffer.tostring(b))
print(demo.readable(\"main.nyk\"))
print(pcall(demo.map, { 1, 2 }, function(x) if x == 2 then error(\"script failed\") end return x end))
print(demo:close())
print(demo.greet(1))
",
    )
    .expect("write main");
    let vm: Run = neyuki()
        .arg(dir.join("main.nyk"))
        .output()
        .expect("run vm")
        .into();
    let exe = dir.join("app");
    let home = dir.join("home");
    let build: Run = neyuki()
        .args(["build", "--native", "--summary", "none"])
        .arg(&dir)
        .arg("-o")
        .arg(&exe)
        .env("NEYUKI_CLANG", &clang)
        .env("NEYUKI_RT_LIB", nyk_rt())
        .output()
        .expect("run neyuki build")
        .into();
    assert!(build.success, "{}", build.stderr);
    assert!(!build.stderr.contains("warning"), "{}", build.stderr);
    // The package can go: the library travels inside the executable.
    std::fs::remove_dir_all(dir.join("neyuki_packages")).expect("remove packages");
    let native: Run = Command::new(&exe)
        .current_dir(&dir)
        .env("NEYUKI_HOME", &home)
        .output()
        .expect("run executable")
        .into();
    assert_eq!(
        vm.stdout, native.stdout,
        "vm: {}\nnative: {}",
        vm.stderr, native.stderr
    );
    assert!(!vm.success && !native.success);
    assert!(
        vm.stderr.contains("native extension is closed"),
        "{}",
        vm.stderr
    );
    assert!(
        native
            .stderr
            .contains("runtime error: native extension is closed"),
        "{}",
        native.stderr
    );
    assert!(home.join("native-cache").is_dir());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Writes `files` into a scratch directory and runs `neyuki args... <dir>
/// -o <dir>/app` there.
fn neyuki_on_project(name: &str, files: &[(&str, &str)], args: &[&str]) -> (PathBuf, Run) {
    let dir = scratch_dir(name);
    for (file, text) in files {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
        std::fs::write(&path, text).expect("write file");
    }
    let mut cmd = neyuki();
    cmd.args(args)
        .arg(&dir)
        .arg("-o")
        .arg(dir.join("app"))
        .env("NEYUKI_RT_LIB", nyk_rt());
    if let Some(clang) = std::env::var_os("NEYUKI_CLANG") {
        cmd.env("NEYUKI_CLANG", clang);
    }
    let out = cmd.output().expect("run neyuki");
    (dir, out.into())
}

/// A runtime library of another ABI version must not link, and the error says
/// what to do.
#[test]
fn a_runtime_with_another_abi_is_a_build_error() {
    let Some(clang) = clang() else {
        return;
    };
    let dir = scratch_dir("other-abi");
    let script = dir.join("app.nyk");
    std::fs::write(&script, "print(1)\n").expect("write script");
    let source = dir.join("other.c");
    std::fs::write(&source, "void __nyk_abi_0(void) {}\n").expect("write source");
    let library = dir.join("other.o");
    let compiled = Command::new(&clang)
        .arg("-c")
        .arg(&source)
        .arg("-o")
        .arg(&library)
        .status()
        .expect("run clang");
    assert!(compiled.success());
    let exe = dir.join("app");
    let build: Run = neyuki()
        .args(["build", "--native", "--summary", "none"])
        .arg(&script)
        .arg("-o")
        .arg(&exe)
        .arg("--rt-lib")
        .arg(&library)
        .env("NEYUKI_CLANG", &clang)
        .output()
        .expect("run neyuki build")
        .into();
    assert!(!build.success);
    assert!(
        build.stderr.contains("does not match this neyuki")
            && build.stderr.contains("crates/nyk_rt/Cargo.toml"),
        "{}",
        build.stderr
    );
    assert!(!exe.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_module_is_a_build_error() {
    // It fails before clang or the runtime library are needed. `emit-llvm`
    // takes the output as a positional argument, so only `build` gets `-o`.
    let files = [(
        "main.nyk",
        "print(1)\nlocal function f() return require(\"nope/missing\") end\n",
    )];
    let (dir, run) = neyuki_on_project("modules_missing", &files, &["build", "--native"]);
    assert!(!run.success);
    assert!(
        run.stderr
            .contains("main.nyk: cannot find module 'nope/missing'"),
        "{}",
        run.stderr
    );
    let out = neyuki()
        .args(["emit-llvm", "--runtime=extern"])
        .arg(&dir)
        .output()
        .expect("run neyuki emit-llvm");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot find module 'nope/missing'"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_dynamic_require_of_an_unknown_module_warns_and_fails_when_run() {
    let Some(clang) = clang() else {
        return;
    };
    let files = [
        (
            "main.nyk",
            "\
print(\"start\")
local n = \"oth\" .. \"er\"
local function load(name) return require(name) end
print(load(n))
",
        ),
        ("other.nyk", "return 1\n"),
    ];
    let mut cmd = neyuki();
    let dir = scratch_dir("modules_dynamic_unknown");
    for (file, text) in files {
        std::fs::write(dir.join(file), text).expect("write file");
    }
    let exe = dir.join(if cfg!(windows) { "app.exe" } else { "app" });
    let build: Run = cmd
        .args(["build", "--native"])
        .arg(&dir)
        .arg("-o")
        .arg(&exe)
        .env("NEYUKI_CLANG", clang)
        .env("NEYUKI_RT_LIB", nyk_rt())
        .output()
        .expect("run neyuki")
        .into();
    assert!(build.success, "{}", build.stderr);
    assert!(
        build.stderr.contains("warning:")
            && build
                .stderr
                .contains("neither is nor starts with a constant string"),
        "{}",
        build.stderr
    );
    let run: Run = Command::new(&exe).output().expect("run executable").into();
    // The Windows C runtime writes stdout in text mode, as "\r\n".
    assert_eq!(run.stdout.replace("\r\n", "\n"), "start\n");
    assert!(!run.success);
    assert!(
        run.stderr
            .contains("runtime error: cannot find module 'other'"),
        "{}",
        run.stderr
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn type_typeof_and_tostring_match_the_vm() {
    check_extern_case(
        "type_typeof_tostring",
        "\
local t = {}
local function f() end
local ip = ipairs(t)
print(type(), type(nil), type(true), type(1), type(1.5), type(\"s\"), type(t), type(f), type(print), type(next), type(ip))
print(typeof(), typeof(nil), typeof(false), typeof(1), typeof(1.5), typeof(\"s\"), typeof(t), typeof(f), typeof(print), typeof(next), typeof(ip))
print(tostring(), tostring(nil), tostring(true), tostring(false), tostring(0), tostring(-42), tostring(1.5), tostring(\"hi\"))
print(tostring(t), tostring(print), tostring(next), tostring(pairs), tostring(ip))
print(t)
",
        Expect::SameAsVm,
    );
}

#[test]
fn tonumber_int_and_float_match_the_vm() {
    check_extern_case(
        "tonumber_int_float",
        "\
print(tonumber(), tonumber(nil), tonumber(true), tonumber({}))
print(tonumber(123), tonumber(1.5), tonumber(\" 42 \"), tonumber(\"+42\"), tonumber(\"-42\"))
print(tonumber(\"1_000\"), tonumber(\"1_000\", 10), tonumber(\"1_0\", 16))
print(tonumber(\"0xff\"), tonumber(\"- 0xff\"), tonumber(\"  + 0Xff  \", 16), tonumber(\"ff\", 16.9))
print(tonumber(\"101\", 2), tonumber(\"z\", 36), tonumber(\"Z\", 36), tonumber(\"0x10\", 16))
print(tonumber(\"3.25\"), tonumber(\"1e3\"), tonumber(\"1e3\", 10), tonumber(\"inf\"), tonumber(\"-inf\"))
print(tonumber(\"abc\"), tonumber(\"- 5\"), tonumber(\"0x_10\"), tonumber(\"_\", 10), tonumber(\"\", 10))
print(tonumber(\"-9223372036854775808\"), int(\"-9223372036854775808\"))
print(int(5), int(3.9), int(-3.9), int(0 / 0), int(1 / 0), int(\"42\"), int(\"+42\"), int(\"-42\"), int(\"1_000\"), int(\"1_\"))
print(float(5), float(1.25), float(\"3.5\"), float(\"-0.25\"))
print(typeof(tonumber(\"42\")), typeof(tonumber(\"3.5\")), typeof(int(3.9)), typeof(float(5)))
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "tonumber_bad_base_low",
        "print(tonumber(\"ff\", 1))\n",
        Expect::Error("bad argument #2 to 'tonumber' (base out of range)"),
    );
    check_extern_case(
        "tonumber_bad_base_high",
        "print(tonumber(\"ff\", 37))\n",
        Expect::Error("bad argument #2 to 'tonumber' (base out of range)"),
    );
    check_extern_case(
        "tonumber_bad_base_str",
        "print(tonumber(\"ff\", \"x\"))\n",
        Expect::Error("bad argument #2 to 'tonumber' (base out of range)"),
    );
    check_extern_case(
        "int_spaces",
        "print(int(\" 42 \"))\n",
        Expect::Error("invalid integer string"),
    );
    check_extern_case(
        "int_leading_underscore",
        "print(int(\"_1\"))\n",
        Expect::Error("invalid integer string"),
    );
    check_extern_case(
        "int_hex",
        "print(int(\"0x10\"))\n",
        Expect::Error("invalid integer string"),
    );
    check_extern_case(
        "int_table",
        "print(int({}))\n",
        Expect::Error("int expects number or string"),
    );
    check_extern_case(
        "float_spaces",
        "print(float(\" 3.5 \"))\n",
        Expect::Error("invalid float string"),
    );
    check_extern_case(
        "float_table",
        "print(float({}))\n",
        Expect::Error("float expects number or string"),
    );
}

#[test]
fn assert_error_and_warn_match_the_vm() {
    check_extern_case(
        "assert_ok",
        "\
print(assert(1, 2, 3))
print(assert(\"yes\"), assert(true), assert(0))
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "assert_no_args",
        "assert()\n",
        Expect::Error("assertion failed"),
    );
    check_extern_case(
        "assert_false_default",
        "print(\"before\")\nassert(false)\n",
        Expect::Error("assertion failed"),
    );
    check_extern_case(
        "assert_false_msg",
        "assert(false, \"boom\")\n",
        Expect::Error("boom"),
    );
    check_extern_case(
        "assert_false_nil",
        "assert(false, nil)\n",
        Expect::Error("nil"),
    );
    check_extern_case(
        "assert_false_num",
        "assert(false, 42)\n",
        Expect::Error("42"),
    );
    check_extern_case("error_default", "error()\n", Expect::Error("error"));
    check_extern_case(
        "error_msg",
        "print(\"before\")\nerror(\"bad input\")\n",
        Expect::Error("bad input"),
    );
    check_extern_case("error_nil", "error(nil)\n", Expect::Error("nil"));

    // Also verify `warn(...)` writes identical stderr to the VM.
    let Some(opt) = llvm_tool("opt") else {
        return;
    };
    let dir = scratch_dir("warn_stderr");
    let script = dir.join("warn.nyk");
    std::fs::write(
        &script,
        "print(\"out\")\nwarn(\"hello \", 42, \" \", true)\nwarn()\n",
    )
    .expect("write script");
    let vm: Run = neyuki().arg(&script).output().expect("run vm").into();
    let Some(native) = run_llvm(&dir, &script, &opt, Mode::Extern) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    assert!(vm.success && native.success);
    assert_eq!(vm.stdout, native.stdout);
    assert_eq!(vm.stderr, native.stderr);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn raw_access_and_rawequal_match_the_vm() {
    check_extern_case(
        "raw_builtins",
        "\
local t = { 10, 20, a = \"x\" }
local u = {}
local function f() end
local function g() end
print(rawget(t, 1), rawget(t, 1.0), rawget(t, \"a\"), rawget(t, \"missing\"), rawget(t, nil), rawget(t, 0 / 0))
local ret = rawset(t, \"b\", 99)
print(ret == t, rawget(t, \"b\"), rawlen(t), rawlen(\"hello\"), rawlen(\"\"))
rawset(t, 3, 30)
print(rawlen(t), t[3])
rawset(t, 3, nil)
rawset(t, \"b\", nil)
print(rawlen(t), rawget(t, \"b\"))
local nan = 0 / 0
print(rawequal(), rawequal(nil, nil), rawequal(true, true), rawequal(true, false))
print(rawequal(1, 1), rawequal(1, 1.0), rawequal(1.5, 1.5), rawequal(0.0, -0.0), rawequal(nan, nan))
print(rawequal(\"ab\", \"a\" .. \"b\"), rawequal(t, t), rawequal(t, u))
print(rawequal(f, f), rawequal(f, g), rawequal(print, print), rawequal(next, next), rawequal(next, pairs))
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "rawget_non_table",
        "print(rawget(1, \"a\"))\n",
        Expect::Error("rawget expects a table"),
    );
    check_extern_case(
        "rawset_non_table",
        "rawset(1, \"a\", 2)\n",
        Expect::Error("rawset expects a table"),
    );
    check_extern_case(
        "rawset_nil_key",
        "rawset({}, nil, 1)\n",
        Expect::Error("table index is nil"),
    );
    check_extern_case(
        "rawlen_no_args",
        "print(rawlen())\n",
        Expect::Error("rawlen expects 1 argument"),
    );
    check_extern_case(
        "rawlen_number",
        "print(rawlen(1))\n",
        Expect::Error("rawlen expects table, string, or buffer"),
    );
}

#[test]
fn next_pairs_ipairs_and_direct_table_for_match_the_vm() {
    check_extern_case(
        "table_iteration",
        "\
local function show_for(t)
  local out = \"\"
  for k, v in t do
    if out ~= \"\" then out = out .. \" \" end
    out = out .. tostring(k) .. \"=\" .. tostring(v)
  end
  return out
end

local function show_pairs(t)
  local out = \"\"
  for k, v in pairs(t) do
    if out ~= \"\" then out = out .. \" \" end
    out = out .. tostring(k) .. \"=\" .. tostring(v)
  end
  return out
end

local function drain(t)
  local out = \"\"
  local k, v = next(t)
  while k ~= nil do
    if out ~= \"\" then out = out .. \" \" end
    out = out .. tostring(k) .. \"=\" .. tostring(v)
    t[k] = nil
    k, v = next(t, k)
  end
  return out
end

local mixed = { 10, 20, y = 4, x = 3 }
mixed[true] = \"t\"
mixed[1.5] = \"f\"
mixed[100] = \"far\"
mixed[-2] = \"neg\"
print(show_for(mixed))
print(show_pairs(mixed))

-- A single variable gets values from a table and keys from pairs.
local sum1 = 0
for v in { 1, 2, 3, extra = 4 } do
  sum1 = sum1 + v
end
local seen2 = \"\"
for k in pairs({ 7, 8, 9, extra = 4 }) do
  seen2 = seen2 .. tostring(k) .. \";\"
end
print(sum1, seen2)

-- Empty table and table with holes.
print(next({}), show_for({}), show_pairs({}))
local holed = { 10, nil, 30, a = 1 }
print(show_for(holed))

-- Table keys preserve identity during iteration.
local key = {}
local by_table = {}
by_table[key] = \"found\"
local seen = nil
for k, v in by_table do
  seen = k
  print(v)
end
print(seen == key)

-- ipairs stops at the first nil, and 1-var ipairs receives indices.
for i, v in ipairs({ \"a\", \"b\", nil, \"d\" }) do
  print(i, v)
end
for i in ipairs({ 10, 20 }) do
  print(\"idx\", i)
end
local sc = 0
for i, v in ipairs(\"hi\") do
  sc = sc + 1
end
print(\"ipairs_str\", sc)

-- Removing the current key while walking with next.
local everything = { 10, 20, 30, y = 4, x = 3 }
everything[true] = \"t\"
everything[0.5] = \"h\"
everything[-1] = \"n\"
everything[100] = \"far\"
print(drain(everything), next(everything))

-- Trimmed array tail next to a hash key below it in order.
local tail = { 1, 2, 3 }
tail[0.5] = \"h\"
print(drain(tail))

-- Removed far integer key next to a float before it in order.
local far = { 1, 2 }
far[0.5] = \"h\"
far[10] = \"far\"
far[20] = \"farther\"
print(drain(far))

-- Removing a key while iterating with `for k, v in pairs(t)`.
local del = { a = 1, b = 2, c = 3, d = 4 }
for k, v in pairs(del) do
  if k == \"b\" then
    del.c = nil
  end
  print(\"kept\", k, v)
end
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "next_non_table",
        "print(next(1))\n",
        Expect::Error("next expects a table"),
    );
    check_extern_case(
        "next_nan_key",
        "print(next({}, 0 / 0))\n",
        Expect::Error("invalid key to 'next'"),
    );
    check_extern_case(
        "pairs_non_table",
        "print(pairs(1))\n",
        Expect::Error("pairs expects a table"),
    );
    check_extern_case(
        "ipairs_non_table",
        "print(ipairs(1))\n",
        Expect::Error("ipairs expects a table, got number"),
    );
    check_extern_case(
        "tfor_non_callable",
        "for x in 123 do print(x) end\n",
        Expect::Error("attempt to call a non-function value"),
    );
}

#[test]
fn floats_print_like_the_vm() {
    // The external runtime formats every printed value, floats included, the
    // way the VM does (shortest round-trip), not with C's `%g`.
    check_extern_case(
        "float_printing",
        "\
local function id(x) return x end
print(id(3.141592653589793), id(0.1) + id(0.2), id(1) / 3, id(100.0), id(1e16), -id(0.0))
print(\"x\" .. id(2.5), tostring(id(1e300) * 10), id(10) / 2)
",
        Expect::SameAsVm,
    );
}

#[test]
fn the_math_library_matches_the_vm() {
    check_extern_case(
        "math_library",
        "\
local function id(x) return x end
print(math.floor(id(3.7)), math.ceil(id(-3.2)), math.round(id(2.5)), math.trunc(id(-2.7)))
print(math.abs(id(-3)), math.abs(id(-2.5)), math.sqrt(id(16)), math.max(1, id(5), 3), math.min(id(2), 0.5))
print(math.max({ 4, 9, 2 }), math.clamp(id(15), 0, 10), math.sign(id(-4)), math.fmod(id(7), 3))
print(math.pi, math.huge, -math.huge, math.tau, math.isnan(math.nan), math.isfinite(id(1)))
print(math.log(id(8), 2), math.log10(id(1000)), math.exp(id(0)), math.pow(id(2), 10), math.lerp(0, 10, id(0.25)))
print(math.modf(id(3.75)))
print(math.frexp(id(8)))
print(math.noise(id(1.5), 2.25, 0.5), math.map(id(5), 0, 10, 0, 100), math.deg(math.pi))
math.randomseed(42)
local r = math.random(1, 6)
print(r >= 1 and r <= 6, math.random() < 1)
print(math.floor, math.sqrt == math.sqrt)
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "math_sqrt_negative",
        "local function id(x) return x end\nprint(\"before\")\nprint(math.sqrt(id(-1)))\n",
        Expect::Error("n must be non-negative"),
    );
}

#[test]
fn the_string_library_and_string_methods_match_the_vm() {
    check_extern_case(
        "string_library",
        "\
local s = \"Hello, World\"
print(s:upper(), s:lower(), s:len(), #s, s:sub(1, 5), s:sub(-5), s:rep(2, \"|\"))
print(s:find(\"World\"), s:find(\"o\", 6), s:find(\"%a+\"), s:match(\"(%a+), (%a+)\"))
print(string.gsub(\"hello world\", \"o\", \"0\"), (\"abc\"):reverse(), string.byte(\"A\"), string.char(72, 105))
print(string.gsub(\"one two\", \"(%w+)\", \"<%1>\"), string.gsub(\"x=1, y=2\", \"(%w+)=(%w+)\", \"%2=%1\"))
print(string.gsub(\"$name is $age\", \"%$(%w+)\", { name = \"Ada\", age = 36 }))
print(string.gsub(\"1 2 3\", \"%d\", function(d) return d * 10 end))
for word in string.gmatch(\"the quick  brown fox\", \"%a+\") do print(word) end
for k, v in string.gmatch(\"a=1, b=2\", \"(%w+)=(%w+)\") do print(k, v) end
print(string.format(\"%5.2f|%d|%s|%x|%X|%q|%-5s|%05d|%g|%e\", 3.14159, 42, \"hi\", 255, 255, \"a\\\"b\", \"ab\", 7, 0.1, 12345.678))
print(string.format(\"%s %s %s %s\", nil, true, 1.5, {} ~= nil))
print((\"  trim me  \"):trim() .. \"|\", (\"xxhixx\"):trim(\"x\"), (\"abc\"):startswith(\"ab\"), (\"abc\"):endswith(\"bc\"))
print(#(\"a,b,,c\"):split(\",\"), (\"a,b,,c\"):split(\",\")[4], (\"héllo\"):count(), string.len(\"héllo\"))
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "gmatch_called_directly",
        "\
local next_word = string.gmatch(\"a bb ccc\", \"%a+\")
print(next_word(), next_word(), next_word(), next_word())
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "library_global_replaced",
        "\
math = { floor = function(x) return \"mine\" end }
print(math.floor(1.5), math.sqrt)
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "string_bad_pattern",
        "print(string.find(\"abc\", \"[a\"))\n",
        Expect::Error("malformed pattern (missing ']')"),
    );
}

#[test]
fn the_table_library_matches_the_vm() {
    check_extern_case(
        "table_library",
        "\
local t = { 5, 3, 8, 1 }
table.insert(t, 9)
table.insert(t, 1, 0)
print(table.concat(t, \",\"), #t, table.remove(t), table.remove(t, 1), table.concat(t, \",\"))
table.sort(t)
print(table.concat(t, \" \"))
table.sort(t, function(a, b) return a > b end)
print(table.concat(t, \" \"))
local words = { \"pear\", \"apple\", \"fig\" }
table.sort(words)
print(table.concat(words, \",\"), table.find(words, \"fig\"), table.find(words, \"kiwi\"))
local people = { { n = \"b\", a = 2 }, { n = \"a\", a = 2 }, { n = \"c\", a = 1 } }
table.sort(people, function(x, y) return x.a < y.a end)
for _, p in people do print(p.n, p.a) end
print(table.unpack({ 1, 2, 3 }))
local packed = table.pack(1, nil, 3)
print(packed.n, packed[3], table.length({ 1, 2, x = 3 }))
local keys = table.keys({ b = 1, a = 2, 10 })
print(table.concat(keys, \",\"), table.concat(table.values({ 7, 8 }), \",\"))
local frozen = table.freeze({ 1, 2 })
print(table.isfrozen(frozen), table.isfrozen({}), table.concat(table.clone(frozen), \"+\"))
print(table.concat(table.move({ 1, 2, 3 }, 1, 3, 2), \",\"), #table.create(4, 0))
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "table_frozen_write",
        "local t = table.freeze({ 1 })\nprint(\"before\")\nt[2] = 1\n",
        Expect::Error("attempted to mutate a frozen table"),
    );
    check_extern_case(
        "table_sort_mixed",
        "local t = { 1, \"a\" }\ntable.sort(t)\n",
        Expect::Error("cannot compare"),
    );
}

#[test]
fn the_buffer_library_matches_the_vm() {
    check_extern_case(
        "buffer_library",
        "\
local b = buffer.create(16)
buffer.writeu8(b, 0, 255)
buffer.writei16(b, 1, -2)
buffer.writeu32(b, 3, 3000000000)
buffer.writef32(b, 7, 1.5)
buffer.writeu16(b, 11, 258, true)
buffer.writestring(b, 13, \"hey\")
print(type(b), #b, buffer.len(b), b)
print(buffer.readu8(b, 0), buffer.readi8(b, 0), buffer.readi16(b, 1), buffer.readu32(b, 3))
print(buffer.readf32(b, 7), buffer.readu16(b, 11, true), buffer.readu16(b, 11), buffer.readstring(b, 13, 3))
local s = buffer.slice(b, 13, 3)
print(buffer.tostring(s), buffer.tohex(s), buffer.equal(s, buffer.fromstring(\"hey\")))
buffer.fill(s, 0, 65)
buffer.writebits(s, 0, 3, 7)
print(buffer.tostring(s), buffer.readbits(s, 0, 8), buffer.tohex(buffer.fromhex(\"cafe\")))
local big = buffer.resize(buffer.fromstring(\"ab\"), 4)
buffer.copy(big, 2, buffer.fromstring(\"cd\"))
print(buffer.tostring(big), b.len)
for _, text in { \"\", \"f\", \"fo\", \"foo\", \"héllo wörld\" } do
    local encoded = buffer.tobase64(buffer.fromstring(text))
    print(encoded, buffer.tostring(buffer.frombase64(encoded)) == text)
end
print(buffer.tostring(buffer.frombase64(\"  aGk=\\n\")), buffer.tohex(buffer.frombase64(\"-_8\")))
print(pcall(buffer.frombase64, \"not base64!\"))
print(pcall(buffer.tobase64, \"text\"))
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "buffer_out_of_bounds",
        "local b = buffer.create(2)\nprint(buffer.readu32(b, 0))\n",
        Expect::Error("buffer access out of bounds"),
    );
}

#[test]
fn the_os_library_matches_the_vm() {
    check_extern_case(
        "stdlib_os",
        "\
local osmod = require(\"@neyuki/os\")
print(osmod == os, type(os.clock()), os.clock() > 1e9)
print(os.date(\"!%Y-%m-%d %H:%M:%S\", 86400 * 365), os.date(\"!%j %a %b\", 0))
local t = os.date(\"!*t\", 1000000000)
print(t.year, t.month, t.day, t.hour, t.min, t.sec, t.wday, t.yday)
local here = os.date(\"*t\", 1700000000)
print(os.time(here) == 1700000000, os.time({ year = 2024, month = 13, day = 1 }) == os.time({ year = 2025, month = 1, day = 1 }))
print(os.difftime(10, 2.5), type(os.time()))
print(os.getenv(\"NEYUKI_SURELY_UNSET_VARIABLE\"), type(os.getenv(\"PATH\")))
local r = os.run(\"echo hello\")
print(r.ok, r.code, (r.stdout:gsub(\"%s+$\", \"\")), r.stderr)
print(os.run({ \"definitely-not-a-program-xyz\" }, { capture = true }) == nil)
",
        Expect::Error("cannot run command"),
    );
    check_extern_case(
        "stdlib_os_more",
        "\
print(#os.args(), os.app().bundled)
os.sleep(0)
os.exit(3)
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "stdlib_os_errors",
        "print(os.date(\"!%Y\", 0))\nos.sleep(-1)\n",
        Expect::Error("seconds must be a non-negative number"),
    );
}

#[test]
fn single_instance_matches_the_vm() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let app = format!("neyuki-llvm-parity-si-{pid}-{nanos}");
    let mut src = format!("local app = \"{app}\"\n");
    src.push_str(
        "\
local inst = os.singleInstance(app)
assert(inst ~= nil and inst:isOpen())
print(\"initial\", inst:poll(), inst:wait(0.02))

local dup = os.singleInstance(app, \"open:hello.txt\")
print(\"dup\", dup)
local ev = inst:poll()
print(\"poll1\", ev.message, #ev.args, inst:poll())

assert(os.singleInstance(app) == nil)
local ev2 = inst:poll()
print(\"poll2\", ev2.message, #ev2.args)

local got = nil
local done = false
task.spawn(function()
    got = inst:wait(5)
    done = true
end)
task.spawn(function()
    task.wait(0.05)
    assert(os.singleInstance(app, \"wake-task\") == nil)
end)
while not done do
    task.wait(0.01)
end
print(\"waited\", got.message)

inst:close()
inst:close()
print(\"closed\", inst:isOpen(), inst:poll(), inst:wait(0.01))

local inst2 = os.singleInstance(app)
assert(inst2 ~= nil and inst2:isOpen())
inst2:close()
print(\"reacquired\", inst2:isOpen())

local function err(...) print(select(2, pcall(...))) end
err(os.singleInstance, \"\")
err(os.singleInstance, \"bad/name\")
err(os.singleInstance, app, 42)
err(inst2.wait, inst2, -1)
",
    );
    check_extern_case("stdlib_os_single_instance", &src, Expect::SameAsVm);
}

#[test]
fn neyuki_io_and_fs_are_compiled_in() {
    // `@neyuki/io` and `@neyuki/fs` are written in Neyuki on runtime natives;
    // the build compiles their bundled source in like any other module.
    check_extern_case(
        "stdlib_io_fs",
        "\
local io = require(\"@neyuki/io\")
local fs = require(\"fs\")
local string = require(\"@neyuki/string\")
local tbl = require(\"table\")
io.write(\"no newline \", 42, \" \")
print(\"then print\")
io.stdout:write(\"chained\"):write(\"!\\n\")
print(fs.join(\"a\", \"b/\", \"c.wav\"), fs.extension(\"x/boom.wav\"), fs.basename(\"x/y.txt\"), fs.dirname(\"x/y.txt\"))
print(fs.exists(\"definitely/not/here.txt\"), fs.isDir(\".\"), fs.info(\"definitely/not/here\"))
local wb = buffer.create(4)
buffer.writeu8(wb, 0, 0x89)
buffer.writeu8(wb, 1, 0x00)
buffer.writeu8(wb, 2, 0xff)
buffer.writeu8(wb, 3, 0x42)
local tmp_bin = fs.join(os.getenv(\"TMPDIR\") ?? os.getenv(\"TEMP\") ?? \"/tmp\", \"neyuki_write_buffer_parity.bin\")
fs.writeBuffer(tmp_bin, wb)
local rb = fs.readBuffer(tmp_bin)
fs.remove(tmp_bin)
print(buffer.len(rb), buffer.readu8(rb, 0), buffer.readu8(rb, 1), buffer.readu8(rb, 2), buffer.readu8(rb, 3))
print(select(2, pcall(fs.writeBuffer, tmp_bin, \"nope\")))
print(string.upper(\"via require\"), tbl.concat({ 1, 2 }, \"-\"), io.stdout.name)
",
        Expect::SameAsVm,
    );
}

#[test]
fn assets_are_embedded_in_the_executable() {
    let Some(clang) = clang() else {
        return;
    };
    let dir = scratch_dir("assets_embedded");
    let write = |file: &str, data: &[u8]| {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
        std::fs::write(&path, data).expect("write file");
    };
    // A tiny WAV file: a RIFF header and four 16-bit samples.
    let mut wav = b"RIFF\x2c\x00\x00\x00WAVEfmt ".to_vec();
    wav.extend_from_slice(&[
        16, 0, 0, 0, 1, 0, 1, 0, 0x40, 0x1f, 0, 0, 0x80, 0x3e, 0, 0, 2, 0, 16, 0,
    ]);
    wav.extend_from_slice(b"data\x08\x00\x00\x00");
    for sample in [0i16, 1200, -3000, 7] {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    write("assets/sfx/boom.wav", &wav);
    write("assets/level.txt", b"##..\n#..#\n");
    write("extra/notes.txt", b"from --asset\n");
    write(
        "main.nyk",
        b"\
local fs = require(\"@neyuki/fs\")
local b = fs.readBuffer(\"assets/sfx/boom.wav\")
print(buffer.readstring(b, 0, 4), buffer.readu32(b, 24), buffer.readu16(b, 34), buffer.readi16(b, 48))
for line in fs.lines(\"./assets//level.txt\") do print(line) end
print(table.concat(fs.list(\"assets\"), \",\"), fs.isDir(\"assets/sfx\"), fs.info(\"assets/sfx/boom.wav\").size)
print(fs.read(\"extra/notes.txt\"))
local ok = fs.exists(\"assets/sfx/boom.wav\")
print(ok)
fs.write(\"assets/level.txt\", \"overwrite\")
",
    );
    let exe = dir.join(if cfg!(windows) { "app.exe" } else { "app" });
    let build: Run = neyuki()
        .args(["build", "--native", "--asset", "extra/notes.txt"])
        .arg(&dir)
        .arg("-o")
        .arg(&exe)
        .env("NEYUKI_CLANG", clang)
        .env("NEYUKI_RT_LIB", nyk_rt())
        .output()
        .expect("run neyuki build --native")
        .into();
    assert!(build.success, "{}", build.stderr);
    // The summary names the assets it embedded.
    assert!(
        build.stderr.contains("embed assets success 3 files"),
        "{}",
        build.stderr
    );
    assert!(
        build.stderr.contains("assets/sfx/boom.wav"),
        "{}",
        build.stderr
    );
    // Run it somewhere else, without the files: they are in the executable.
    let elsewhere = scratch_dir("assets_embedded_run");
    let run: Run = Command::new(&exe)
        .current_dir(&elsewhere)
        .output()
        .expect("run executable")
        .into();
    assert_eq!(
        run.stdout.replace("\r\n", "\n"),
        "RIFF\t8000\t16\t-3000\n##..\n#..#\nlevel.txt,sfx\ttrue\t52\nfrom --asset\n\ntrue\n"
    );
    assert!(!run.success);
    assert!(
        run.stderr
            .contains("runtime error: `assets/level.txt` is bundled with the app and read-only"),
        "{}",
        run.stderr
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&elsewhere);
}

#[test]
fn the_build_summary_shows_every_step() {
    let Some(_) = clang() else {
        return;
    };
    let files = [
        ("main.nyk", "local m = require(\"mod\")\nprint(m.x)\n"),
        ("mod.nyk", "return { x = 1 }\n"),
    ];
    let (dir, run) = neyuki_on_project("summary_ok", &files, &["build", "--native"]);
    assert!(run.success, "{}", run.stderr);
    for want in [
        "Build Summary: 7/7 steps succeeded",
        "└─ link app success",
        "├─ compile app.o success clang -O2",
        "emit LLVM IR success",
        "resolve modules success 2 modules",
        "main.nyk 1 function",
        "mod.nyk 1 function",
        "embed assets success none",
        "runtime success",
    ] {
        assert!(
            run.stderr.contains(want),
            "missing {:?} in\n{}",
            want,
            run.stderr
        );
    }
    let _ = std::fs::remove_dir_all(&dir);

    let files = [("main.nyk", "print(1)\n")];
    let (dir, run) = neyuki_on_project(
        "summary_quiet",
        &files,
        &["build", "--native", "--summary", "failures"],
    );
    assert!(run.success, "{}", run.stderr);
    assert!(!run.stderr.contains("Build Summary"), "{}", run.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    let files = [("main.nyk", "require(\"nope\")\n")];
    let (dir, run) = neyuki_on_project(
        "summary_failure",
        &files,
        &["build", "--native", "--summary", "failures"],
    );
    assert!(!run.success);
    assert!(
        run.stderr
            .contains("Build Summary: 0/7 steps succeeded; 1 failed")
            && run.stderr.contains("resolve modules failure")
            && run.stderr.contains("install")
            && run.stderr.contains("transitive failure")
            && run.stderr.contains("embed assets skipped"),
        "{}",
        run.stderr
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn globals_and_builtin_reassignment_match_the_vm() {
    check_extern_case(
        "global_table_member_access",
        "\
global G = { x = 42, y = \"ok\" }
print(G.x, G.y)
G.x = 99
print(G.x)
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "builtin_type_reassignment",
        "\
local orig_type = type
type = function(v) return \"custom:\" .. orig_type(v) end
print(type(1), orig_type(1))
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "builtin_print_reassignment",
        "\
local orig_print = print
local seen = {}
print = function(a, b)
  seen[#seen + 1] = tostring(a) .. \":\" .. tostring(b)
end
print(\"hi\", 7)
orig_print(seen[1])
",
        Expect::SameAsVm,
    );
    check_case(
        "conditional_print_alias",
        "\
local function custom(x) return x * 10 end
local p = custom or print
print(p(3))
local q = false or print
q(\"fallback\")
",
        Expect::SameAsVm,
    );
}

#[test]
fn print_functions_prints_function_not_nil() {
    // Neither runtime knows closure names, so a closure prints as
    // `function`; the external runtime names natives as the VM does.
    check_modes(
        "print_fn_builtin",
        "\
local function f() end
print(f, print)
",
        &Expect::Output("function\tfunction\n"),
        &[Mode::Builtin],
    );
    check_extern_case(
        "print_fn_extern",
        "\
local function f() end
print(f, print, type)
",
        Expect::Output("function\tnative function(print)\tnative function(type)\n"),
    );
}

#[test]
fn numeric_for_zero_step_and_extreme_bounds() {
    check_case(
        "for_zero_int_step",
        "for i = 1, 5, 0 do print(i) end\n",
        Expect::Error("numeric for step cannot be zero"),
    );
    check_case(
        "for_zero_float_step",
        "for i = 1, 5, 0.0 do print(i) end\n",
        Expect::Error("numeric for step cannot be zero"),
    );
    check_case(
        "for_i64_max_terminates",
        "\
local hi = 9223372036854775807
for i = hi - 1, hi, 1 do
  print(i)
end
",
        Expect::SameAsVm,
    );
    check_case(
        "for_i64_min_terminates",
        "\
local lo = -9223372036854775807 - 1
for i = lo + 1, lo, -1 do
  print(i)
end
for i = lo, lo, 1 do
  print(i)
end
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "for_float_step_typeof",
        "\
for i = 1, 3, 0.5 do
  print(typeof(i), i)
end
",
        Expect::SameAsVm,
    );
}

#[test]
fn many_sibling_and_deeply_nested_closures_do_not_collide() {
    let mut src = String::new();
    src.push_str("local sum = 0\n");
    for i in 0..105 {
        src.push_str(&format!(
            "local function f{i}() local function inner() return {i} end return inner() end\nsum = sum + f{i}()\n"
        ));
    }
    src.push_str(
        "\
local function d0()
  local function d1()
    local function d2()
      local function d3()
        local function d4()
          local function d5()
            local function d6()
              local function d7()
                local function d8()
                  local function d9()
                    local function d10()
                      local function d11()
                        return 77
                      end
                      return d11()
                    end
                    return d10()
                  end
                  return d9()
                end
                return d8()
              end
              return d7()
            end
            return d6()
          end
          return d5()
        end
        return d4()
      end
      return d3()
    end
    return d2()
  end
  return d1()
end
print(sum, d0())
",
    );
    check_case("many_and_deep_closures", &src, Expect::SameAsVm);
}

#[test]
fn table_edge_keys_next_float_and_tfor_two_tables() {
    check_extern_case(
        "table_key_2_pow_63_distinct_from_i64_max",
        "\
local t = {}
local max_i = 9223372036854775807
local two63 = 2.0 ^ 63
t[max_i] = \"max\"
t[two63] = \"two63\"
print(t[max_i], t[two63])
",
        Expect::Output("max\ttwo63\n"),
    );
    check_extern_case(
        "next_with_float_integer_key",
        "\
local arr = { 10, 20 }
local k, v = next(arr, 1.0)
print(k, v)
",
        Expect::Output("2\t20\n"),
    );
    check_extern_case(
        "tfor_two_tables_does_not_corrupt_second",
        "\
local t1 = { 10, 20 }
local t2 = { 99, 100 }
local function gen() return t1, t2 end
local sum = 0
for v in gen() do
  sum = sum + v
end
print(sum, #t2, t2[1], t2[2])
",
        Expect::Output("30\t2\t99\t100\n"),
    );
}

#[test]
fn empty_varargs_and_zero_spread_return() {
    check_case(
        "empty_varargs_builtin",
        "\
local function id(...) return ... end
local function wrap(...) return id(...) end
print(wrap())
",
        Expect::SameAsVm,
    );
    check_extern_case(
        "empty_varargs_extern",
        "\
local function id(...) return ... end
local function wrap(...) return id(...) end
print(wrap(), select(\"#\", wrap()))
",
        Expect::SameAsVm,
    );
}

#[test]
fn pcall_and_xpcall_catch_errors_like_the_vm() {
    check_extern_case(
        "pcall_catches",
        "\
print(pcall(function(a, b) return a + b, a * b end, 3, 4))
print(pcall(error, \"boom\"))
print(pcall(error, 42))
print(pcall(error))
print(try(function() assert(false, \"nope\") end))
print(pcall(function() assert(nil) end))
local function deep(n)
    if n == 0 then error(\"bottom\") end
    return deep(n - 1)
end
print(pcall(deep, 50))
print(pcall(function()
    local ok, msg = pcall(error, \"inner\")
    error(\"outer after \" .. msg)
end))
print(xpcall(function() error(\"x\") end, function(m) return \"handled: \" .. m end))
print(xpcall(function(a) return a, \"fine\" end, print, 7))
print(xpcall(function() error(\"x\") end, function(m) error(\"again\") end))
local t = { 3, 1, 2 }
print(pcall(table.sort, t, function(a, b) error(\"no compare\") end))
print(pcall(string.rep))
print(select(\"#\", pcall(function() end)))
local count = 0
for i = 1, 100 do
    if not pcall(function() if i % 2 == 0 then error(\"even\") end end) then count += 1 end
end
print(count)
-- errors raised by the generated code itself; their wording differs
print((pcall(function() return nil + 1 end)), (pcall(function() local f = nil; f() end)))
print((pcall(function() local t = nil; return t.x end)), (pcall(function() return {} < {} end)))
error(\"uncaught after all that\")
",
        Expect::Error("uncaught after all that"),
    );
}

#[test]
fn structs_match_the_vm() {
    check_extern_case(
        "structs",
        "\
struct Point {
    x: number,
    y: number = 0,
    label: string?,
}
function Point:len2() return self.x * self.x + self.y * self.y end
function Point:__add(o) return Point { x = self.x + o.x, y = self.y + o.y } end
local p = Point { x = 3 }
local q = Point.new(1, 2, \"q\")
print(p, q, p + q, p:len2(), Point.is(p), Point.is({}), getmetatable(q) == Point)
p.x = 10
p.label = \"set\"
print(p.x, p.label, p)
p.label = nil
p.label = \"again\"
print(p.label)

-- the errors name the field
local function says(f, text)
    local ok, err = pcall(f)
    print(ok, string.find(err, text, 1, true) ~= nil)
end
says(function() p[\"z\"] = 1 end, \"no field 'z'\")
says(Point.new, \"missing field 'x'\")
local extra = { x = 1, z = 2 }
says(function() return Point(extra) end, \"unknown field 'z'\")

-- a default is evaluated for every instance
local n = 0
struct Item {
    id: number = (function() n += 1; return n end)(),
}
print(Item {}.id, Item.new().id, Item { id = 9 }.id, n)
",
        Expect::SameAsVm,
    );
}

#[test]
fn or_range_and_struct_patterns_match_the_vm() {
    // The same program and output `tests/match_patterns.rs` checks on the VM.
    let expected = include_str!("fixtures/match_patterns.out")
        .replace("\r\n", "\n")
        .replace("\\t", "\t");
    check_extern_case(
        "match_patterns",
        include_str!("fixtures/match_patterns.nyk"),
        Expect::Output(Box::leak(expected.into_boxed_str())),
    );
}

#[test]
fn metatables_match_the_vm() {
    check_extern_case(
        "metatables",
        "\
local Vec = {}
Vec.__index = Vec
function Vec.new(x, y) return setmetatable({ x = x, y = y }, Vec) end
function Vec:len2() return self.x * self.x + self.y * self.y end
Vec.__add = function(a, b) return Vec.new(a.x + b.x, a.y + b.y) end
Vec.__sub = function(a, b) return Vec.new(a.x - b.x, a.y - b.y) end
Vec.__mul = function(a, b)
    if type(a) == \"number\" then return Vec.new(a * b.x, a * b.y) end
    if type(b) == \"number\" then return Vec.new(a.x * b, a.y * b) end
    return a.x * b.x + a.y * b.y
end
Vec.__div = function(a, b) return Vec.new(a.x / b, a.y / b) end
Vec.__pow = function(a, n) return \"pow \" .. n end
Vec.__unm = function(a) return Vec.new(-a.x, -a.y) end
Vec.__eq = function(a, b) return a.x == b.x and a.y == b.y end
Vec.__lt = function(a, b) return a:len2() < b:len2() end
Vec.__le = function(a, b) return a:len2() <= b:len2() end
Vec.__len = function(a) return 2 end
Vec.__concat = function(a, b)
    local function s(v) return type(v) == \"table\" and `({v.x},{v.y})` or tostring(v) end
    return s(a) .. s(b)
end
Vec.__tostring = function(a) return `Vec({a.x}, {a.y})` end
local a, b = Vec.new(1, 2), Vec.new(3, 4)
print(a + b, a - b, a * b, 2 * a, a * 3, b / 2, a ^ 3, -a)
print(a == Vec.new(1, 2), a ~= Vec.new(1, 2), a == b, rawequal(a, Vec.new(1, 2)))
print(a < b, a <= b, a > b, a >= b, #a, a .. \"!\", \"<\" .. b, a .. b)
print(tostring(a), string.format(\"%s|%5s\", b, \"x\"), a:len2(), getmetatable(a) == Vec)

-- inheritance through an __index chain, and __index functions
local Base = { kind = \"base\" }
Base.__index = Base
function Base.hello(self) return \"hello from \" .. self.kind end
local Derived = setmetatable({ kind = \"derived\" }, Base)
Derived.__index = Derived
local obj = setmetatable({}, Derived)
print(obj.kind, obj:hello(), obj.missing, rawget(obj, \"kind\"))
local defaults = setmetatable({}, { __index = function(t, k) return k .. \"?\" end })
print(defaults.color, defaults[1], rawget(defaults, \"color\"))

-- __newindex tables and functions; existing keys are set directly
local log = {}
local store = {}
local proxy = setmetatable({ known = 1 }, {
    __newindex = function(t, k, v) log[#log + 1] = k; rawset(t, k, v * 10) end,
})
proxy.known = 2
proxy.fresh = 3
print(proxy.known, proxy.fresh, #log, log[1])
local redirect = setmetatable({}, { __newindex = store, __index = store })
redirect.a = 5
print(rawget(redirect, \"a\"), store.a, redirect.a)

-- __call, also through a callable table
local counter = setmetatable({ n = 0 }, { __call = function(self, by) self.n += by or 1; return self.n end })
print(counter(), counter(5), counter.n)
local outer = setmetatable({}, { __call = counter })
print(outer(), pcall(setmetatable({}, {})))

-- __pairs, __metatable, clearing, table.clone
local ordered = setmetatable({}, { __pairs = function(t)
    local i = 0
    return function() i += 1; if i <= 3 then return i, i * i end end, t, nil
end })
local seen = {}
for k, v in pairs(ordered) do seen[#seen + 1] = `{k}={v}` end
print(table.concat(seen, \" \"))
local locked = setmetatable({}, { __metatable = \"locked\" })
print(getmetatable(locked), pcall(setmetatable, locked, {}))
local plain = setmetatable({}, Vec)
print(getmetatable(setmetatable(plain, nil)), getmetatable(\"s\"), getmetatable(1))
local copy = table.clone(a)
print(getmetatable(copy) == Vec, copy + b)
print(pcall(setmetatable, 1, {}), pcall(setmetatable, {}, 2))

-- errors without a metamethod, and a frozen table
print(pcall(function() return {} + 1 end))
local frozen = table.freeze(setmetatable({}, { __newindex = function() end }))
print(pcall(function() frozen.x = 1 end))
local loop = {}
setmetatable(loop, { __index = loop })
print(loop.anything)
",
        Expect::SameAsVm,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn uncaught_errors_show_where_they_happened() {
    if clang().is_none() {
        return;
    }
    let dir = scratch_dir("error_location");
    std::fs::create_dir_all(dir.join("util")).expect("create the module directory");
    std::fs::write(
        dir.join("util/sum.nyk"),
        "local M = {}\nfunction M.sum(list)\n    local total = 0\n    for _, v in ipairs(list) do\n        total = total + v\n    end\n    return total\nend\nreturn M\n",
    )
    .expect("write the module");
    let script = dir.join("main.nyk");
    std::fs::write(
        &script,
        "local util = require(\"util/sum\")\nlocal function run(list)\n    local n = util.sum(list)\n    return n + 1\nend\nprint(run({ 1, 2 }))\nprint(pcall(run, { {} }))\nprint(run({ 1, {} }))\n",
    )
    .expect("write the script");
    let trace_of = |stderr: &str| -> Vec<String> {
        stderr
            .lines()
            .skip_while(|line| !line.contains("= stack backtrace:"))
            .map(str::to_string)
            .collect()
    };
    let vm = neyuki()
        .current_dir(&dir)
        .arg("main.nyk")
        .output()
        .expect("run on the VM");
    let vm_trace = trace_of(&String::from_utf8_lossy(&vm.stderr));
    assert_eq!(vm_trace.len(), 4, "{vm_trace:?}");
    for level in ["-O0", "-O1"] {
        let exe = dir.join(format!("app{level}"));
        let build = Command::new(env!("CARGO_BIN_EXE_neyuki"))
            .env("NEYUKI_RT_LIB", nyk_rt())
            .args(["build", "--native", "--summary", "none", level])
            .arg(&script)
            .arg("-o")
            .arg(&exe)
            .output()
            .expect("build");
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        let binary = std::fs::read(&exe).expect("read the executable");
        let place = dir.to_string_lossy().into_owned();
        assert!(
            !binary.windows(place.len()).any(|w| w == place.as_bytes()),
            "the executable reveals where it was built"
        );
        let out = Command::new(&exe).output().expect("run");
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        let (message, trace) = stderr.split_once('\n').expect("a message and a trace");
        assert!(message.starts_with("runtime error: "), "{stderr}");
        assert_eq!(
            trace,
            "  --> util/sum.nyk:5\n  = stack backtrace:\n     0: <anonymous> at util/sum.nyk:5\n     1: run at main.nyk:3\n     2: main at main.nyk:8\n",
            "{level}"
        );
        assert_eq!(trace_of(&stderr), vm_trace, "{level}");
    }
}

#[test]
fn protected_calls_yield_like_on_the_vm() {
    check_extern_case(
        "yield_in_pcall",
        include_str!("yield_in_pcall.nyk"),
        Expect::SameAsVm,
    );
}

#[test]
fn seeded_random_matches_the_vm() {
    check_extern_case(
        "seeded_random",
        "\
for _, seed in ipairs({ 0, 42, -7, 1.5, 1 << 70, -(1 << 90) - 3 }) do
    math.randomseed(seed)
    for _ = 1, 5 do
        print(math.random(), math.random(6), math.random(-100, 100))
    end
    print(math.random(1 << 80), math.random(-(1 << 63), (1 << 63) - 1), math.random(0, 1 << 64))
end
",
        Expect::SameAsVm,
    );
}

#[test]
fn zero_bytes_in_strings_match_the_vm() {
    check_extern_case(
        "zero_bytes",
        r#"
local a, b = "x\0y", "x\0z"
local built = "x" .. string.char(0) .. "y"
print(#a, #built, a == built, a == b, a < b, b <= a, a ~= "x", "x" < a, a == "x", "" == "\0")
print((a .. b):byte(1, -1))
local io = require("@neyuki/io")
io.write(a, "|", built, "\n")
print(a, built)
local t = { [a] = 1, x = 2, ["\0"] = 3 }
print(t[built], t["x\0z"], t.x, t["\0"], t[""])
t[built] = nil
print(t[a], t.x)
local names = { "b\0b", "b", "b\0a", "", "\0" }
table.sort(names)
for i, s in ipairs(names) do print(i, #s, s:byte(1, -1)) end
print(#table.concat({ a, b }, "\0"), a:find("\0", 1, true), a:upper():byte(1, -1))
print(a:rep(2, "\0"):byte(1, -1))
print(#string.format("%s|%s", a, "y"), a:reverse():byte(1, -1))
print(tostring(a) == built, tonumber("1\0"), #tostring(a))
print(type(1) == "number", type(a) == "string", type(1) < "string")
print(#buffer.readstring(buffer.fromstring(a), 0, 3), buffer.tohex(buffer.fromstring(built)))
print(pcall(error, a))
"#,
        Expect::SameAsVm,
    );
}

#[test]
fn string_pack_matches_the_vm() {
    check_extern_case(
        "string_pack",
        r#"
local function hex(s) return (s:gsub(".", function(c) return string.format("%02x", utf8.codepoint(c)) end)) end
for _, f in ipairs({ "<", ">", "=" }) do
    print(hex(string.pack(f .. "bBhHi3I3lLjJ", -1, 255, -2, 65535, -3, 9, -4, 5, -6, 7)))
    print(string.unpack(f .. "bBhHi3I3lLjJ", string.pack(f .. "bBhHi3I3lLjJ", -1, 255, -2, 65535, -3, 9, -4, 5, -6, 7)))
    print(hex(string.pack(f .. "fdn", 1.5, -0.1, 3)))
    print(string.unpack(f .. "fdn", string.pack(f .. "fdn", 1.5, -0.1, 3)))
    print(string.unpack(f .. "zs1s4c6", string.pack(f .. "zs1s4c6", "h\u{e9}", 12, "", "abc")))
    print(string.unpack(f .. "i16I16", string.pack(f .. "i16I16", -(2 ^ 1) * 1 // 1, 1 << 100)))
end
print(string.unpack("J", string.pack("j", -1)))
print(hex(string.pack("!4 b i4 x b Xi4", 1, 2, 3)), string.packsize("!4 b i4 x b Xi4"), string.packsize("!i1i8"))
print(string.unpack("b", string.pack("bbb", 1, 2, 3), 2), string.unpack("b", string.pack("bbb", 1, 2, 3), -1))
for _, f in ipairs({
    function() return string.pack("b", 200) end,
    function() return string.pack("B", 256) end,
    function() return string.pack("i17", 1) end,
    function() return string.pack("i4", 1.5) end,
    function() return string.pack("i4", "x") end,
    function() return string.pack("i4") end,
    function() return string.pack("d", {}) end,
    function() return string.pack("d", 1 << 2000) end,
    function() return string.pack("z", {}) end,
    function() return string.pack("z", "a\0b") end,
    function() return string.pack("c2", "abc") end,
    function() return string.pack("c", "abc") end,
    function() return string.pack("s1", ("x"):rep(300)) end,
    function() return string.pack("c44609609668", "x") end,
    function() return string.pack("q", 1) end,
    function() return string.pack("X") end,
    function() return string.pack("!3 i3", 1) end,
    function() return string.pack({}) end,
    function() return string.packsize("z") end,
    function() return string.unpack("i4", "abc") end,
    function() return string.unpack("z", "abc") end,
    function() return string.unpack("s1", string.pack("b", 9)) end,
    function() return string.unpack("b", "a", 5) end,
    function() return string.unpack("b", "\u{20ac}") end,
    function() return string.unpack("b") end,
}) do
    print(pcall(f))
end
"#,
        Expect::SameAsVm,
    );
}

#[test]
fn deferred_calls_match_the_vm() {
    check_case(
        "defer",
        "\
defer print(\"main\")
local n = 1
local function two() return 1, 2 end
local function fixed(...)
    defer do n = 5 end
    local m = n
    defer do m = 7 end
    return m, n
end
local function spread(...)
    defer print(\"outer\", ...)
    do
        defer print(\"inner\", two())
        return \"first\", fixed(...)
    end
end
print(spread(1, nil, 3))
for i = 1, 4 do
    defer print(\"end\", i)
    if i == 2 then continue end
    if i == 3 then break end
    print(i)
end
local i = 0
repeat
    i += 1
    local done = i == 2
    defer do print(\"repeat\", i) end
until done
defer do
    defer print(\"nested\")
    print(\"block\")
end
print(\"end\")
",
        Expect::SameAsVm,
    );
    // An error that ends the program runs them before it is printed.
    check_case(
        "defer_uncaught",
        "\
defer print(\"main\")
local function f(a, b)
    defer print(\"first\")
    defer do
        print(\"second\")
    end
    return a // b
end
print(f(1, 0))
",
        Expect::Error("division by zero"),
    );
    check_case(
        "defer_replaces_the_error",
        "\
local function idiv(a, b) return a // b end
local function neg(a) return -a end
defer print(\"last\")
defer do print(idiv(1, 0)) end
defer print(\"middle\")
print(neg(\"a\"))
",
        Expect::Error("division by zero"),
    );
    // Everything else: `pcall`, coroutines, tasks and method calls.
    check_extern_case("defer_script", include_str!("defer.nyk"), Expect::SameAsVm);
    check_extern_case(
        "defer_nil",
        "defer print(\"kept\")\nlocal f = nil\ndefer f()\n",
        Expect::Error("attempt to defer a call to a nil value"),
    );
}

#[test]
fn coroutines_match_the_vm() {
    check_extern_case(
        "coroutines",
        "\
local co = coroutine.create(function(a) local b = coroutine.yield(a + 1); return b * 2 end)
print(type(co), typeof(co), tostring(co), co.__type, rawget(co, \"_id\") ~= nil)
print(coroutine.resume(co, 1))
print(coroutine.status(co))
print(coroutine.resume(co, 5))
print(coroutine.status(co), coroutine.resume(co))
print(coroutine.running())
print(coroutine.isyieldable())

-- generators, several values each way, and shared upvalues
local function range(n)
    return coroutine.wrap(function()
        for i = 1, n do coroutine.yield(i, i * i) end
        return \"done\"
    end)
end
local gen = range(3)
print(gen()); print(gen()); print(gen()); print(gen())
print(pcall(gen))
local total = 0
local adder = coroutine.wrap(function(...)
    local args = { ... }
    while true do
        for _, v in args do total += v end
        args = { coroutine.yield(total) }
    end
end)
print(adder(1, 2), adder(10), adder(), total)

-- nesting: status from inside, running, a coroutine resuming another
local outer
local inner = coroutine.create(function()
    print(\"inner sees outer\", coroutine.status(outer))
    local me, main = coroutine.running()
    print(coroutine.status(me), main, coroutine.isyieldable())
    coroutine.yield(\"from inner\")
end)
outer = coroutine.create(function()
    print(coroutine.resume(inner))
    coroutine.yield(\"from outer\")
    print(coroutine.resume(inner))
    print(coroutine.resume(inner))
end)
print(coroutine.resume(outer))
print(coroutine.resume(outer))
print(coroutine.status(outer), coroutine.status(inner))

-- errors stay inside the coroutine; resuming yourself fails
print(coroutine.resume(coroutine.create(function() error(\"inside\") end)))
print(coroutine.resume(coroutine.create(function() local x = nil; return x.field end)))
local selfish
selfish = coroutine.create(function() return coroutine.resume(selfish) end)
print(coroutine.resume(selfish))
print(pcall(coroutine.yield, 1))
print(coroutine.resume(coroutine.create(function() return pcall(coroutine.yield) end)))
local sorter = coroutine.create(function()
    table.sort({ 3, 2, 1 }, function(a, b) coroutine.yield(); return a < b end)
end)
print(coroutine.resume(sorter))
local wrapped_fail = coroutine.wrap(function() error(\"wrapped\") end)
print(pcall(wrapped_fail))

-- deep recursion on a coroutine stack, and pcall inside one
local deep = coroutine.wrap(function()
    local function down(n) if n == 0 then return 0 end return 1 + down(n - 1) end
    coroutine.yield(down(400))
    local ok, msg = pcall(function() error(\"caught inside\") end)
    coroutine.yield(ok, msg)
end)
print(deep()); print(deep())

-- close
local paused = coroutine.create(function() coroutine.yield(1); print(\"never\") end)
coroutine.resume(paused)
print(coroutine.close(paused), coroutine.status(paused), coroutine.resume(paused))
print(coroutine.close(coroutine.create(print)), coroutine.close(co))
print(pcall(coroutine.status, 1), coroutine.status({}), pcall(coroutine.create, 1))
local copy = table.clone(co)
print(type(copy), coroutine.status(copy))
",
        Expect::SameAsVm,
    );
}

#[test]
fn tasks_match_the_vm() {
    check_extern_case(
        "tasks",
        "\
local task = require(\"@neyuki/task\")
print(task == require(\"task\"), type(task.spawn))
local log = {}
local function note(s) table.insert(log, s) end

-- spawn runs at once, until the task first waits
local t = task.spawn(function(a, b)
    note(\"spawned \" .. a .. b)
    local dt = task.wait()
    note(\"resumed \" .. tostring(dt >= 0))
    task.wait(0.01)
    note(\"slept\")
end, \"x\", \"y\")
print(type(t), coroutine.status(t))

-- defer runs on the next pass, in order; delay after its deadline
task.defer(function(v) note(\"deferred \" .. v) end, 1)
task.defer(function(v) note(\"deferred \" .. v) end, 2)
task.delay(0.005, function(v) note(\"delayed \" .. v) end, \"d\")

-- a thread can be scheduled too
local co = coroutine.create(function(v) note(\"thread \" .. v); coroutine.yield(); note(\"never\") end)
task.defer(co, \"t\")

-- cancel unschedules and closes
local doomed = task.delay(0.001, function() note(\"cancelled ran\") end)
task.cancel(doomed)
print(coroutine.status(doomed))
local sleeper = task.spawn(function() task.wait(10); note(\"woke\") end)
task.cancel(sleeper)

-- the main program's wait runs the others
local waited = task.wait(0.02)
print(waited >= 0.02)
for _, s in log do print(s) end
print(coroutine.status(t), coroutine.status(co))

-- wait inside a plain coroutine parks it too, and later tasks still run
task.spawn(function()
    local gen = coroutine.wrap(function() task.wait(0.001); coroutine.yield(\"from gen\") end)
    print(\"in task\", coroutine.isyieldable())
end)

-- errors in the arguments
print(pcall(task.spawn, 1))
print(pcall(task.delay, -1, print))
print(pcall(task.delay, \"soon\", print))
print(pcall(task.wait, 0 / 0))
print(pcall(task.cancel, {}))
print(pcall(task.defer))

task.defer(function() print(\"after main\") end)
print(\"main end\")
",
        Expect::SameAsVm,
    );
}

#[test]
fn task_errors_fail_the_program_after_the_rest_ran() {
    check_extern_case(
        "task_errors",
        "\
task.spawn(function() error(\"first\") end)
task.defer(function() local x = nil; return x.y end)
task.delay(0.001, function() print(\"still runs\") end)
print(\"main end\")
",
        Expect::Error("2 tasks raised an error"),
    );
}

/// A native package parks a task on its event pump (`api->task_park`), and
/// asks the scheduler when the next task is due and to run them.
#[cfg(unix)]
#[test]
fn native_packages_park_tasks() {
    let Some(clang) = clang() else {
        return;
    };
    if llvm_tool("opt").is_none() {
        return;
    }
    let dir = scratch_dir("native_package_tasks");
    demo_native_package(&dir, &clang);
    std::fs::write(
        dir.join("neyuki.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .expect("write manifest");
    std::fs::write(
        dir.join("main.nyk"),
        "\
local demo = require(\"@pkg/tester/demo/native\")
local task = require(\"@neyuki/task\")
print(\"due before\", demo.due())
local poller = task.spawn(function()
    local events = demo.poll(5)
    print(\"events\", #events, events[1], events[2])
    print(\"timed out\", #demo.poll(0.01))
    local ok, caught = pcall(demo.poll, 5)
    print(\"in pcall\", ok, #caught, caught[1])
    local got = demo.poll(5)
    print(\"main wait\", #got, got[1])
    got = demo.poll(5)
    print(\"run_tasks\", #got, got[1])
    demo.poll(5)
    print(\"never\")
end)
print(\"spawned\", coroutine.status(poller), demo.due())
print(\"inline\", #demo.poll(1))
demo.emit(\"a\"); demo.emit(\"b\")
task.wait(0.05)
demo.emit(\"p\")
task.wait(0.02)
demo.emit(\"c\")
task.wait(0.02)
demo.emit(\"d\")
demo.run(0.0)
print(\"after run\")
demo.fail_next()
print(\"main end\")
",
    )
    .expect("write main");
    let vm: Run = neyuki()
        .arg(dir.join("main.nyk"))
        .output()
        .expect("run vm")
        .into();
    let exe = dir.join("app");
    let build: Run = neyuki()
        .args(["build", "--native", "--summary", "none"])
        .arg(&dir)
        .arg("-o")
        .arg(&exe)
        .env("NEYUKI_CLANG", &clang)
        .env("NEYUKI_RT_LIB", nyk_rt())
        .output()
        .expect("run neyuki build")
        .into();
    assert!(build.success, "{}", build.stderr);
    let native: Run = Command::new(&exe)
        .current_dir(&dir)
        .env("NEYUKI_HOME", dir.join("home"))
        .output()
        .expect("run executable")
        .into();
    assert_eq!(
        vm.stdout, native.stdout,
        "vm: {}\nnative: {}",
        vm.stderr, native.stderr
    );
    assert!(vm.stdout.contains("in pcall\ttrue\t1\tp"), "{}", vm.stdout);
    assert!(vm.stdout.contains("run_tasks\t1\td"), "{}", vm.stdout);
    assert!(!vm.success && !native.success);
    for stderr in [&vm.stderr, &native.stderr] {
        assert!(
            stderr.contains("task error: the pump failed")
                && stderr.contains("a task raised an error"),
            "{}",
            stderr
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bit_and_utf8_match_the_vm() {
    check_extern_case(
        "bit_utf8",
        "\
print(bit == bit32, bit == require(\"@neyuki/bit\"), bit32 == require(\"bit32\"), utf8 == require(\"@neyuki/utf8\"))
print(bit.band(0xff, 0x0f, 7), bit.band(), bit.bor(1, 2, 4), bit.bxor(0xedb88320, 1), bit.bnot(0))
print(bit.lshift(1, 31), bit.lshift(1, 32), bit.rshift(-1, 28), bit.arshift(-256, 4), bit.arshift(0x80000000, 31))
print(bit.rol(0x80000001, 1), bit.ror(1, 1), bit.btest(6, 3), bit.btest(4, 3))
print(bit.extract(0xf0, 4, 4), bit.extract(5, 0), bit.replace(0, 3, 4, 2), bit.replace(0xff, 0, 0))
print(bit.tohex(255), bit.tohex(255, -4), bit.tohex(-1, 2), bit.tohex(1, 10), bit.tobit(0xffffffff), bit.tobit(2.9))
print(bit.band(1099511627779, 7), bit.band(-1.5, 0xff))
local function err(...) print(select(2, pcall(...))) end
err(bit.band, \"x\"); err(bit.bnot); err(bit.rshift, 1); err(bit.extract, 1, 31, 2); err(bit.tohex, 1, 65)
err(bit.band, 1 / 0); err(bit.replace, 1, 2)
print(bit.band, bit32.bxor)

local s = \"héllo wörld €\"
print(utf8.len(s), #s, utf8.char(72, 233, 8364, 128512), utf8.codepoint(s, 2), utf8.codepoint(s, 1, 3))
print(utf8.sub(s, 2, 4), utf8.sub(s, -3), utf8.sub(s, 5, 2), utf8.offset(s, 3), utf8.offset(s, -1), utf8.offset(s, 0, 3))
print(utf8.offset(s, 100), utf8.len(s, 4), utf8.len(s, 1, 2))
for p, c in utf8.codes(\"aé€\") do print(p, c) end
for ch in utf8.chars(\"añ😀\") do print(ch, #ch) end
local it = utf8.chars(\"xy\"); print(it(), it(), it(), type(it))
err(utf8.char, -1); err(utf8.char, \"a\"); err(utf8.char, 0x110000); err(utf8.char, 1.5); err(utf8.char, 1e30); err(utf8.char, 65, nil); err(utf8.codepoint, s, 3); err(utf8.len, s, 100)
err(utf8.offset, s, 1, 3); err(utf8.len); err(utf8.sub, 5); err(utf8.offset, s)
",
        Expect::SameAsVm,
    );
}

#[test]
fn json_matches_the_vm() {
    check_extern_case(
        "json",
        "\
print(json == require(\"@neyuki/json\"), json == require(\"json\"))
print(json.encode(nil), json.encode(true), json.encode(false), json.encode(42), json.encode(2.5))
print(json.encode(\"a\\\"b\\\\c\\n\\t\\r\"))
print(json.encode({ 1, 2, 3 }), json.encode({}), json.encode(json.array()))
print(json.encode({ b = 1, a = 2, c = { x = true, y = json.null } }))
print(json.encode({ b = 1, a = 2 }, { indent = 2 }))
print(json.encode({ 1, 2 }, { indent = \"\\t\" }))
print(json.encode({ a = { b = { 1, 2 }, c = {} }, d = json.array() }, { indent = 2 }))
print(json.encode({ a = { 1, { x = true } } }, { indent = \"\\t\" }))
print(json.encode({ only = 1 }, { sortKeys = false }))
local unsorted = json.encode({ b = 1, a = 2 }, { sortKeys = false })
local decoded_unsorted = json.decode(unsorted)
print(decoded_unsorted.a, decoded_unsorted.b, #unsorted)

local t = json.decode('{\"a\":1,\"b\":[true,false,null,\"hi\\\\uD83D\\\\uDE00\"],\"c\":null}')
print(t.a, t.b[1], t.b[2], t.b[3], t.b[4], t.c)
local kept = json.decode('{\"k\":null}', { keepNull = true })
print(kept.k == json.null, tostring(json.null), getmetatable(json.null), json.encode(kept))

local obj = setmetatable({ v = 7 }, { __tojson = function(self) return { wrapped = self.v } end })
print(json.encode(obj))

local deep = {}
local cur = deep
for i = 1, 257 do
    cur[1] = {}
    cur = cur[1]
end

local cyc = {}
cyc.self = cyc
local bad_tojson = setmetatable({}, { __tojson = function(self) return self end })
local function err(...) print(select(2, pcall(...))) end
err(json.encode, cyc)
err(json.encode, bad_tojson)
err(json.encode, deep)
err(json.encode, 0 / 0)
err(json.encode, 1 / 0)
err(json.encode, print)
err(json.encode, 1, \"bad\")
err(json.encode, 1, { indent = 99 })
err(json.decode)
err(json.decode, 123)
err(json.decode, \"01\")
err(json.decode, \"{bad}\")
err(json.decode, string.rep(\"[\", 257) .. string.rep(\"]\", 257))
err(json.array, json.null)
err(json.array, 42)
",
        Expect::SameAsVm,
    );
}

#[test]
fn net_and_spawn_match_the_vm() {
    check_extern_case(
        "net_spawn",
        "\
local net = require(\"@neyuki/net\")

-- UDP sendTo / receive / connect / send
local a = net.udp({ host = \"127.0.0.1\", port = 0 })
local b = net.udp({ host = \"127.0.0.1\", port = 0 })
print(a:isOpen(), b:isOpen())
print(a:sendTo(\"ping\", \"127.0.0.1\", b.port))
local data, host, port = b:receive(2)
print(buffer.tostring(data), host, port == a.port)
a:connect(\"127.0.0.1\", b.port)
print(a:send(buffer.fromstring(\"pong\")))
local data2 = b:receive(2)
print(buffer.tostring(data2))
print(b:receive(0))
a:close()
b:close()
print(a:isOpen(), b:isOpen())

-- WebSocket server + client running cooperatively on task.spawn
local srv = net.listenWebSocket({ host = \"127.0.0.1\", port = 0 })
local log = {}
local done = false
task.spawn(function()
    local peer = srv:accept(5)
    log.path = peer.path
    log.hdr = peer.headers[\"x-test\"]
    local msg, kind = peer:receive()
    log.s1 = msg .. \":\" .. kind
    peer:send(\"echo:\" .. msg)
    local bin, bkind = peer:receive()
    log.s2 = buffer.tostring(bin) .. \":\" .. bkind
    peer:send(\"bye\")
    peer:close()
end)
task.spawn(function()
    local cli = net.websocket(srv.url .. \"/chat\", { headers = { [\"X-Test\"] = \"ok\" } })
    cli:send(\"hello\")
    local reply, rkind = cli:receive()
    log.c1 = reply .. \":\" .. rkind
    cli:send(buffer.fromstring(\"bin42\"))
    local fin, fkind = cli:receive()
    log.c2 = fin .. \":\" .. fkind
    cli:close()
    done = true
end)
while not done do
    task.wait(0.01)
end
srv:close()
print(log.path, log.hdr, log.s1, log.c1, log.s2, log.c2, srv:isOpen())

-- os.spawn & net.spawn piped stdout + wait
local p = net.spawn(\"echo spawned_ok\", { stdout = \"pipe\" })
local out = p.stdout:read(64)
local code = p:wait()
print(string.trim(buffer.tostring(out)), code, p:isRunning())

-- Argument & closed-state errors
local function err(...) print(select(2, pcall(...))) end
err(net.connect, 123, 80)
err(net.websocket, \"http://example.com\")
err(a.send, a, \"x\")
",
        Expect::SameAsVm,
    );
}

#[test]
fn crypto_matches_the_vm() {
    check_extern_case(
        "crypto",
        "\
local crypto = require(\"@neyuki/crypto\")
print(crypto.hash(\"hello\", \"sha256\"))
print(crypto.hmac(\"hello\", \"secret\", \"sha256\", \"base64url\"))
print(crypto.equals(\"abc\", \"abc\"), crypto.equals(\"abc\", \"abd\"))
print(crypto.pbkdf2(\"pass\", \"salt\", { iterations = 100, length = 16 }))
print(crypto.hkdf(crypto.encode(\"secretkey\", \"hex\"), { salt = \"salt\", info = \"info\", length = 16, encoding = \"hex\" }))
print(crypto.encode(\"hello\", \"base64\"), crypto.decode(crypto.encode(\"hello\", \"base64\"), \"base64\"))
print(crypto.encode(\"hi\", \"hex\"), crypto.decode(\"6869\", \"hex\"))

local key = crypto.generateKey(\"aes-256-gcm\")
local ct = crypto.encrypt(\"payload\", key, { algorithm = \"aes-256-gcm\", aad = \"aad\" })
print(crypto.decrypt(ct, key, { algorithm = \"aes-256-gcm\", aad = \"aad\" }))

local kp = crypto.generateKeyPair(\"ed25519\")
local sig = crypto.sign(\"msg\", kp.privateKey)
print(crypto.verify(\"msg\", sig, kp.publicKey), crypto.verify(\"msg2\", sig, kp.publicKey))

local a = crypto.generateKeyPair(\"x25519\")
local b = crypto.generateKeyPair(\"x25519\")
print(crypto.sharedSecret(a.privateKey, b.publicKey) == crypto.sharedSecret(b.privateKey, a.publicKey))

local id = crypto.uuid()
print(#id, string.sub(id, 15, 15))
print(crypto.randomInt(10, 10))
",
        Expect::SameAsVm,
    );
}

#[test]
fn http_matches_the_vm() {
    check_extern_case(
        "http",
        "\
local http = require(\"@neyuki/http\")

-- Pure helpers: URL encoding/decoding, query, cookies, signed cookies, multipart
print(http.encode(\"hello world+1/2\"), http.decode(\"hello+world%2B1%2F2\"))
local p, q = http.parseQuery(\"/items?b=2&a=hello+world\")
print(p, q.a, q.b, http.query({ a = 1, b = \"hi there\" }))
print(http.formatCookie(\"sid\", \"abc\", { path = \"/\", httpOnly = true, expires = 0 }))
local cookies = http.parseCookies(\"a=1; b=two\")
print(cookies.a, cookies.b)
local signed = http.signCookie(\"user42\", \"s3cr3t\")
print(http.unsignCookie(signed, \"s3cr3t\"), http.unsignCookie(signed, \"wrong\"))
local mp = http.parseMultipart(
    \"--b1\\r\\nContent-Disposition: form-data; name=\\\"k\\\"\\r\\n\\r\\nv1\\r\\n\" ..
    \"--b1\\r\\nContent-Disposition: form-data; name=\\\"f\\\"; filename=\\\"a.txt\\\"\\r\\n\" ..
    \"Content-Type: text/plain\\r\\n\\r\\nDATA\\r\\n--b1--\\r\\n\",
    \"multipart/form-data; boundary=b1\"
)
print(mp.fields.k, mp.files.f.filename, mp.files.f.size, buffer.tostring(mp.files.f.data))

-- Cooperative HTTP server (router + JSON + multi-cookies) and client on task.spawn
local router = http.router()
router:get(\"/hello/:name\", function(ctx)
    ctx:setCookie(\"c1\", \"v1\", { path = \"/\" })
    ctx:setCookie(\"c2\", \"v2\", { httpOnly = true })
    return http.json({ greeting = \"hi \" .. ctx.params.name, tag = ctx.query.tag })
end)
router:post(\"/echo\", function(ctx)
    local payload = ctx:json()
    return http.json({ n = payload.n * 2, tok = ctx:header(\"x-token\") }, 201)
end)

local srv = http.listen({ host = \"127.0.0.1\", port = 0 })
local log = {}
local done = false
task.spawn(function()
    for _ = 1, 3 do
        local req = srv:accept(5)
        if req != nil then
            router:handle(req)
        end
    end
end)
task.spawn(function()
    local base = \"http://127.0.0.1:\" .. tostring(srv.port)
    local r1 = http.get(base .. \"/hello/neyuki?tag=ok\")
    log.s1 = r1.status
    log.ok1 = r1.ok
    log.b1 = r1.body
    local sc = r1:headerValues(\"set-cookie\")
    log.scn = #sc
    log.sc1 = sc[1]
    log.sc2 = sc[2]

    local r2 = http.post(base .. \"/echo\", json.encode({ n = 21 }), {
        headers = { [\"Content-Type\"] = \"application/json\", [\"X-Token\"] = \"abc\" },
    })
    log.s2 = r2.status
    log.b2 = r2.body

    local raw = __http_request(\"GET\", base .. \"/hello/stream?tag=s\", nil, nil, 5, true, nil, true)
    local chunks = {}
    while true do
        local chunk = __http_read(raw.stream, 8)
        if chunk == nil then break end
        chunks[#chunks + 1] = buffer.tostring(chunk)
    end
    __http_end(raw.stream)
    log.s3 = raw.status
    log.b3 = table.concat(chunks)
    done = true
end)
while not done do
    task.wait(0.01)
end
srv:close()
print(log.s1, log.ok1, log.b1, log.scn, log.sc1, log.sc2)
print(log.s2, log.b2)
print(log.s3, log.b3)

-- Error cases
local function err(...) print(select(2, pcall(...))) end
err(http.decode, \"%ZZ\")
err(http.listen, { host = \"127.0.0.1\", port = 70000 })
",
        Expect::SameAsVm,
    );
}

#[test]
fn toml_csv_yaml_match_the_vm() {
    check_extern_case(
        "toml_csv_yaml",
        "\
local toml = require(\"@neyuki/toml\")
local csv = require(\"@neyuki/csv\")
local yaml = require(\"@neyuki/yaml\")

-- TOML decode + encode
local tdoc = toml.decode([==[
title = \"neyuki\"
count = 0x2a
flag = true
when = 2026-12-20 08:30Z
[server]
host.name = 'localhost'
ports = [80, 443]
[[items]]
name = \"a\"
[[items]]
name = \"b\"
]==])
print(tdoc.title, tdoc.count, tdoc.flag, tdoc.when, tdoc.server.host.name, tdoc.server.ports[2], tdoc.items[2].name)
print(toml.encode({ b = 1, a = \"hi\", sub = { x = true }, list = { { k = 1 }, { k = 2 } } }))

-- CSV decode + encode
local rows = csv.decode(\"name,note\\r\\nalice,\\\"hi, \\\"\\\"bob\\\"\\\"\\\"\\r\\n\\r\\ncharlie,ok\\n\", { header = true })
print(#rows, rows[1].name, rows[1].note, rows[2].name, rows[2].note)
local semi = csv.decode(\"1;2;3\\n4;5;6\", { delimiter = \";\" })
print(semi[1][2], semi[2][3])
print(csv.encode({ { b = 2, a = \"x,y\" }, { b = 3, a = \"z\" } }, { columns = { \"a\", \"b\" } }))
print(csv.encode({ { \"\" }, { \"a\", 10, true } }))

-- YAML decode, decodeAll, shared null sentinel, anchors/merges, encode
print(yaml.null == json.null, tostring(yaml.null))
local ydoc = yaml.decode([[
defaults: &def
  host: localhost
  port: 5432
service:
  <<: *def
  port: 6432
  empty: ~
  norway: NO
  hex: 0xFF
  oct: 0o755
  arr: [1, 2, 3]
]], { keepNull = true })
print(ydoc.service.host, ydoc.service.port, ydoc.service.empty == yaml.null, ydoc.service.norway, ydoc.service.hex, ydoc.service.oct, ydoc.service.arr[3])
local docs = yaml.decodeAll(\"---\\na: 1\\n---\\nb: 2\\n\")
print(#docs, docs[1].a, docs[2].b)
print(yaml.encode({ b = \"yes\", a = { 1, 2 }, empty = yaml.null, note = \"line1\\nline2\\n\" }, { indent = 2 }))
print(yaml.encode(json.array()))

-- Error cases
local function err(...) print(select(2, pcall(...))) end
err(toml.decode, \"a = 1\\na = 2\")
err(toml.encode, { 1, 2 })
err(csv.decode, '\"unclosed')
err(csv.decode, \"a,a\\n1,2\", { header = true })
err(yaml.decode, \"a: 1\\na: 2\")
err(yaml.decode, \"---\\n1\\n---\\n2\")
err(yaml.encode, 1, { indent = 9 })
",
        Expect::SameAsVm,
    );
}

/// Everything here is made many times over and counted with some slack: a
/// stale word on the stack may keep an object or two alive, and which ones
/// depends on the code LLVM generates.
#[test]
fn garbage_collection_matches_the_vm() {
    check_extern_case(
        "gc_semantics",
        r#"
print(collectgarbage(), collectgarbage("collect"), collectgarbage("isrunning"))
collectgarbage("stop")
print(collectgarbage("isrunning"))
collectgarbage("restart")
print(collectgarbage("isrunning"), type(collectgarbage("count")))
print(pcall(collectgarbage, "nope"))

-- Weak keys and values, and what is never weak: strings and functions.
local keys = setmetatable({}, { __mode = "k" })
local vals = setmetatable({}, { __mode = "v" })
local kept = {}
local function fill()
    for i = 1, 100 do
        keys[{}] = i
        vals["v" .. i] = { i }
        vals["b" .. i] = buffer.create(8)
        vals["s" .. i] = "s" .. i
        vals["f" .. i] = function() return i end
    end
    keys[kept] = "kept"
    vals.kept = kept
end
pcall(fill)
collectgarbage()
local function count(t, prefix)
    local n = 0
    for k, _ in pairs(t) do
        if type(k) ~= "string" or string.sub(k, 1, #prefix) == prefix then n = n + 1 end
    end
    return n
end
print(count(keys, "") < 10, keys[kept], count(vals, "v") < 10, count(vals, "b") < 10)
print(count(vals, "s"), count(vals, "f"), vals.f7(), vals.s100, vals.kept == kept)

-- A finalizer runs once and may bring its table back with all it leads to.
local ran, back = 0, {}
local function finalizers()
    for i = 1, 100 do
        local t = { i = i, child = { i = i } }
        setmetatable(t, { __gc = function(x)
            ran = ran + 1
            back[#back + 1] = x
            collectgarbage()
        end })
    end
end
pcall(finalizers)
collectgarbage()
print(ran > 90, ran <= 100, #back == ran)
local before = ran
for i, t in back do assert(t.child.i == t.i) end
back = {}
collectgarbage()
print(ran - before < 10)
"#,
        Expect::SameAsVm,
    );
}

#[test]
fn finalizers_run_newest_first_and_their_errors_are_raised() {
    let Some(clang) = clang() else { return };
    let dir = scratch_dir("gc_finalizers");
    let script = dir.join("main.nyk");
    std::fs::write(
        &script,
        r#"
collectgarbage("stop")
local order = {}
local function finalizers()
    for i = 1, 100 do
        setmetatable({}, { __gc = function() order[#order + 1] = i end })
    end
end
pcall(finalizers)
collectgarbage()
local sorted = true
for i = 2, #order do sorted = sorted and order[i] < order[i - 1] end
print(#order > 90, sorted)
local after = 0
local function failing()
    for i = 1, 100 do
        setmetatable({}, { __gc = function() after = after + 1 error("from __gc") end })
    end
end
pcall(failing)
local ok, err = pcall(collectgarbage)
print(ok, err, after > 90)
"#,
    )
    .expect("write script");
    let exe = dir.join(if cfg!(windows) { "app.exe" } else { "app" });
    let run = build_and_run(&script, &exe, &clang);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        run.stdout.replace("\r\n", "\n"),
        "true\ttrue\nfalse\tfrom __gc\ttrue\n",
        "{}",
        run.stderr
    );
}

/// Builds `script` natively and runs it once, without stress.
fn build_and_run(script: &Path, exe: &Path, clang: &Path) -> Run {
    let build = neyuki()
        .args(["build", "--native"])
        .arg(script)
        .arg("-o")
        .arg(exe)
        .env("NEYUKI_CLANG", clang)
        .env("NEYUKI_RT_LIB", nyk_rt())
        .output()
        .expect("run neyuki build --native");
    assert!(build.status.success(), "{:?}", build);
    Command::new(exe).output().expect("run executable").into()
}

/// Values that only a library function holds while it calls the program.
#[test]
fn callbacks_may_allocate_while_a_library_function_holds_values() {
    check_extern_case(
        "gc_callbacks",
        r#"
local function churn()
    local t = {}
    for i = 1, 20 do t[i] = { "x" .. i } end
    return #t
end
local words = {}
for i = 1, 40 do words[i] = "w" .. (i * 7 % 41) end
table.sort(words, function(a, b) churn() return a < b end)
print(table.concat(words, " "))

print((string.gsub("one two three", "%a+", function(w) churn() return w .. "!" end)))
print(string.format("%s %s", setmetatable({}, { __tostring = function() churn() return "a" .. churn() end }), "b" .. churn()))

local json = require("@neyuki/json")
local list = {}
for i = 1, 5 do
    list[i] = setmetatable({}, { __tojson = function()
        for k = 1, 5 do list[k] = nil end
        churn()
        return { n = "i" .. i }
    end })
end
print(json.encode(list))

local obj = setmetatable({}, {
    __index = function(_, k) churn() return k .. "?" end,
    __call = function(_, a, b) churn() return b .. a end,
    __concat = function(a, b) churn() return "cat" .. churn() end,
    __pairs = function(t) churn() return next, { p = "q" .. churn() }, nil end,
})
print(obj["k" .. churn()], obj("a" .. churn(), "b" .. churn()), obj .. "x")
for k, v in pairs(obj) do print(k, v) end
print(pcall(function(...) churn() return ... end, "p" .. churn(), { 1 } ~= nil))
print(xpcall(function() error("e" .. churn()) end, function(m) churn() return type(m) end))
print(select(2, (function(...) churn() return ... end)("s" .. churn(), "t" .. churn())))

-- A string key assigned again through an equal string: the table must keep
-- the one it finds the entry by.
local t = {}
t["key" .. churn()] = 1
t["key" .. churn()] = 2
churn()
print(t.key20, next(t))
"#,
        Expect::SameAsVm,
    );
}

#[test]
fn coroutines_and_tasks_keep_what_they_hold() {
    check_extern_case(
        "gc_coroutines",
        r#"
local function churn()
    local t = {}
    for i = 1, 20 do t[i] = { "x" .. i } end
    return #t
end
local function gen(name)
    return coroutine.create(function(a)
        local held = { name .. a }
        local got = coroutine.yield(held[1] .. "-" .. churn())
        churn()
        return held[1] .. got
    end)
end
local a, b = gen("a"), gen("b")
print(coroutine.resume(a, "1" .. churn()))
print(coroutine.resume(b, "2" .. churn()))
churn()
print(coroutine.resume(a, "3" .. churn()))
print(coroutine.resume(b, "4" .. churn()))

-- One coroutine inside another, allocating on both stacks.
local outer = coroutine.wrap(function()
    local mine = "outer" .. churn()
    local inner = coroutine.wrap(function()
        local own = "inner" .. churn()
        coroutine.yield(own)
        churn()
        coroutine.yield(own .. churn())
    end)
    coroutine.yield(mine .. inner())
    coroutine.yield(mine .. inner())
end)
print(outer(), churn(), outer())

-- A coroutine that is only reachable through the scheduler.
for i = 1, 3 do
    task.spawn(function(name)
        local held = { name .. i }
        task.wait(0.001 * i)
        churn()
        print(held[1])
    end, "task" .. churn())
end
task.defer(function(v) churn() print(v) end, "deferred" .. churn())
task.wait(0.05)
print("end")
"#,
        Expect::SameAsVm,
    );
}

/// Each loop would need gigabytes, or more stacks than the system maps, if
/// what it drops were not freed.
#[test]
fn memory_stays_bounded() {
    let Some(clang) = clang() else { return };
    let dir = scratch_dir("gc_bounded");
    let script = dir.join("main.nyk");
    std::fs::write(
        &script,
        r#"
local function bounded(name)
    print(name, collectgarbage("count") < 64 * 1024)
end
for i = 1, 200 do
    local big = table.create(1000000, i)
    assert(big[5] == i)
end
bounded("tables")
for i = 1, 300 do
    local s = string.rep("x", 10000000)
    assert(#s == 10000000)
end
bounded("strings")
for i = 1, 300 do
    local b = buffer.create(10000000)
    assert(buffer.len(b) == 10000000)
end
bounded("buffers")
local function list(length)
    local node = nil
    for i = 1, length do node = { next = node } end
    return node
end
for i = 1, 30 do assert(list(100000).next ~= nil) end
bounded("lists")
for i = 1, 40000 do
    local co = coroutine.wrap(function() coroutine.yield(i) end)
    assert(co() == i)
end
bounded("coroutines")
for i = 1, 1000000 do
    local t = {}
    t.f = function() return t end
end
bounded("cycles")
"#,
    )
    .expect("write script");
    let exe = dir.join(if cfg!(windows) { "app.exe" } else { "app" });
    let run = build_and_run(&script, &exe, &clang);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        run.stdout.replace("\r\n", "\n"),
        "tables\ttrue\nstrings\ttrue\nbuffers\ttrue\nlists\ttrue\ncoroutines\ttrue\ncycles\ttrue\n",
        "{}",
        run.stderr
    );
}

#[test]
fn big_integers_match_the_vm() {
    check_extern_case(
        "big_integers",
        include_str!("big_integers.nyk"),
        Expect::SameAsVm,
    );
}

#[test]
fn table_fields_match_the_vm() {
    check_extern_case(
        "table_fields",
        include_str!("table_fields.nyk"),
        Expect::SameAsVm,
    );
}

#[test]
fn struct_layout_matches_the_vm() {
    check_extern_case(
        "struct_layout",
        include_str!("struct_layout.nyk"),
        Expect::SameAsVm,
    );
}

#[test]
fn number_constants_match_the_vm() {
    check_extern_case(
        "number_constants",
        include_str!("number_constants.nyk"),
        Expect::SameAsVm,
    );
}

/// Every operator on every pair of operands around the edges of 64-bit
/// integers and of what a float holds exactly, errors included.
#[test]
fn number_operators_match_the_vm() {
    check_extern_case(
        "number_operators",
        "\
local min = -9223372036854775807 - 1
local vals = {
    0, 1, -1, 3, -7, 63, 64, -64, 9223372036854775807, min,
    9223372036854775808, 18446744073709551616, -18446744073709551617,
    123456789012345678901234567890, 9007199254740993,
    0.0, -0.5, 1.5, -3.0, 9007199254740992.0, 9223372036854775808.0, 1e30,
    math.huge, \"x\", true, {},
}
local ops = {
    function(a, b) return a + b end,
    function(a, b) return a - b end,
    function(a, b) return a * b end,
    function(a, b) return a / b end,
    function(a, b) return a // b end,
    function(a, b) return a % b end,
    function(a, b) return a ^ b end,
    function(a, b) return a & b end,
    function(a, b) return a | b end,
    function(a, b) return a ~ b end,
    function(a, b) return a << b end,
    function(a, b) return a >> b end,
    function(a, b) return a <<< b end,
    function(a, b) return a >>> b end,
    function(a, b) return a == b end,
    function(a, b) return a ~= b end,
    function(a, b) return a < b end,
    function(a, b) return a <= b end,
    function(a, b) return a > b end,
    function(a, b) return a >= b end,
    function(a) return -a end,
    function(a) return ~a end,
}
for o, op in ipairs(ops) do
    for i, a in ipairs(vals) do
        for j, b in ipairs(vals) do
            local ok, r = pcall(op, a, b)
            local text = tostring(r)
            print(o, i, j, ok, typeof(r), #text, string.sub(text, 1, 40))
        end
    end
end
",
        Expect::SameAsVm,
    );
}

#[test]
fn struct_construction_matches_the_vm() {
    check_extern_case(
        "struct_construction",
        include_str!("struct_construction.nyk"),
        Expect::SameAsVm,
    );
}

#[test]
fn results_match_the_vm() {
    check_extern_case("result", include_str!("result.nyk"), Expect::SameAsVm);
    check_extern_case(
        "result_errors",
        "local function f(r) return r? end\nprint(f(Result.Ok(1)), pcall(f, 1), pcall(f, Result))\nf(\"text\")\n",
        Expect::Error("'?' expects a Result, got string"),
    );
}

#[test]
fn value_blocks_and_struct_literals_match_the_vm() {
    check_extern_case(
        "value_blocks",
        include_str!("value_blocks.nyk"),
        Expect::SameAsVm,
    );
}

#[test]
fn ffi_matches_the_vm() {
    let extra = r#"
local ffi = require("@neyuki/ffi")

-- BigInt u64 round-trip and raw/unsafe helpers on a live allocation.
local p = ffi.alloc(24)
ffi.write(p, "u64", 18446744073709551610, 0)
print(ffi.read(p, "u64", 0))
ffi.writeUnsafe(p, "i32", -321, 8)
print(ffi.readUnsafe(p, "i32", 8))
ffi.write(p, "u8", 111, 16)
ffi.write(p, "u8", 107, 17)
ffi.write(p, "u8", 0, 18)
print(ffi.readCStringUnsafe(p + 16))
print(ffi.readCString(nil), ffi.readCString(0))
ffi.free(p)

-- Error parity
local function err(...) print(select(2, pcall(...))) end
err(ffi.sizeof, "void")
err(ffi.sizeof, "nope")
err(ffi.alloc, 0)

-- Windows C runtime symbols (msvcrt.dll)
if (os.getenv("OS") != nil) then
    local c = ffi.open("msvcrt.dll", {
        strlen = { args = { "string" }, returns = "usize" },
        abs = { args = { "i32" }, returns = "i32" },
        ldexp = { args = { "f64", "i32" }, returns = "f64" },
    })
    print(c.strlen("neyuki"), c.abs(-77), c.ldexp(0.75, 4))
    print(c:close(), c:close())
    err(c.abs, 1)
end
"#;
    let source = format!("{}\n{}", include_str!("ffi.nyk"), extra);
    check_extern_case("ffi", &source, Expect::SameAsVm);
}

#[cfg(unix)]
#[test]
fn ffi_open_and_load_extension_match_the_vm() {
    let Some(clang) = clang() else {
        return;
    };
    if llvm_tool("opt").is_none() {
        return;
    }
    let dir = scratch_dir("ffi_dynamic");
    let ext = if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    let build_so = |name: &str| {
        let out_path = dir.join(format!("lib{name}.{ext}"));
        let out = Command::new(&clang)
            .args(["-shared", "-fPIC", "-O1", "-o"])
            .arg(&out_path)
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/native")
                    .join(format!("{name}.c")),
            )
            .output()
            .expect("run clang");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out_path
    };
    let demo_c = build_so("demo_c");
    let demo_ext = build_so("demo_ext");
    let script = dir.join("main.nyk");
    std::fs::write(
        &script,
        format!(
            r#"
local ffi = require("@neyuki/ffi")
local c = ffi.open({:?}, {{
    mix = {{ args = {{ "i32", "f64", "i64", "f32", "u8", "f64" }}, returns = "f64" }},
    scale = {{ args = {{ "f32", "i32" }}, returns = "f32" }},
    sum8 = {{ args = {{ "i64", "i64", "i64", "i64", "i64", "i64" }}, returns = "i64" }},
    fsum8 = {{ args = {{ "f64", "f64", "f64", "f64", "f64", "f64", "f64", "f64" }}, returns = "f64" }},
    neg8 = {{ args = {{ "i8" }}, returns = "i8" }},
    wrap16 = {{ args = {{ "u32" }}, returns = "u16" }},
    minus_one = {{ returns = "i32" }},
    is_even = {{ args = {{ "i32" }}, returns = "bool" }},
}})
print(c.mix(1, 2.0, 3, 4.0, 5, 6.0), c.scale(1.5, 4), c.sum8(1, 2, 3, 4, 5, 6), c.fsum8(1, 2, 3, 4, 5, 6, 7, 8))
print(c.neg8(5), c.wrap16(65537), c.minus_one(), c.is_even(4), c.is_even(3))
print(c:close(), c:close(), select(2, pcall(c.minus_one)))

local ext = ffi.loadExtension({:?})
print(ext.greet("native"))
print(ext.stats({{ 4, 1.5, 9 }}))
local doubled = ext.map({{ 1, 2, 3 }}, function(x) return x * 2 end)
print(#doubled, doubled[1], doubled[2], doubled[3])
local ok, err = pcall(ext.map, {{ 1 }}, function() error("nope") end)
print(ok, string.find(tostring(err), "nope") != nil)
local buf = buffer.fromstring("abc")
print(ext.reverse(buf) == buf, buffer.tostring(buf))
print(ext.readable("main.nyk"))
local again = ext.map({{ 5 }}, function(x) ext:close() return x end)
print(again[1], pcall(ext.greet, "late"))
"#,
            demo_c.display().to_string(),
            demo_ext.display().to_string(),
        ),
    )
    .expect("write script");

    let vm: Run = neyuki().arg(&script).output().expect("run vm").into();
    let exe = dir.join("app");
    let build: Run = neyuki()
        .args(["build", "--native", "--summary", "none"])
        .arg(&script)
        .arg("-o")
        .arg(&exe)
        .env("NEYUKI_CLANG", &clang)
        .env("NEYUKI_RT_LIB", nyk_rt())
        .output()
        .expect("run neyuki build")
        .into();
    assert!(build.success, "{}", build.stderr);
    assert!(!build.stderr.contains("warning"), "{}", build.stderr);
    let native: Run = Command::new(&exe)
        .current_dir(&dir)
        .output()
        .expect("run executable")
        .into();
    let stressed: Run = Command::new(&exe)
        .current_dir(&dir)
        .env("NEYUKI_GC_STRESS", "1")
        .output()
        .expect("run executable under gc stress")
        .into();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(vm.success, "vm: {}", vm.stderr);
    assert!(native.success, "native: {}", native.stderr);
    assert!(stressed.success, "stressed: {}", stressed.stderr);
    assert_eq!(vm.stdout, native.stdout);
    assert_eq!(vm.stdout, stressed.stdout);
}

#[test]
fn struct_computed_default_roots_remaining_defaults_across_gc() {
    check_extern_case(
        "struct_default_gc_roots",
        "\
local S
local base = 20
local suffix = \"!\"
local function wipe()
    S.new = nil
    setmetatable(S, nil)
    collectgarbage()
    return 10
end
struct Box {
    a: number = wipe(),
    b: number = base + 2,
    c: string = \"ok\" .. suffix,
}
S = Box
local inst = S {}
print(inst.a, inst.b, inst.c, getmetatable(inst) == S)
",
        Expect::SameAsVm,
    );
}

#[test]
fn table_sort_restores_array_on_comparator_error() {
    check_extern_case(
        "table_sort_error_recovery",
        "\
local t = { 3, 1, 4, 1, 5 }
local ok, err = pcall(table.sort, t, function(a, b)
    if a == 4 or b == 4 then
        error(\"boom\")
    end
    return a < b
end)
print(ok, string.find(tostring(err), \"boom\") ~= nil, #t)
local sum = 0
for i = 1, #t do
    sum += t[i]
end
print(sum)

local f = { 2, 1 }
local ok2, err2 = pcall(table.sort, f, function(a, b)
    table.freeze(f)
    return a < b
end)
print(ok2, string.find(tostring(err2), \"frozen\") ~= nil)
",
        Expect::SameAsVm,
    );
}

#[test]
fn failed_require_is_not_cached_as_empty_table() {
    check_files(
        "require_error_cleanup",
        &[
            (
                "main.nyk",
                "\
local state = require(\"state\")
local ok1, err1 = pcall(function() return require(\"flaky\") end)
print(ok1, string.find(tostring(err1), \"not ready\") ~= nil)
local ok2, err2 = pcall(function() return require(\"flaky\") end)
print(ok2, string.find(tostring(err2), \"not ready\") ~= nil)
state.allow = true
local m1 = require(\"flaky\")
local m2 = require(\"flaky\")
print(m1.ok, m1 == m2)
",
            ),
            ("state.nyk", "return { allow = false }\n"),
            (
                "flaky.nyk",
                "\
local state = require(\"state\")
if not state.allow then
    error(\"not ready\")
end
return { ok = 42 }
",
            ),
        ],
        &Expect::SameAsVm,
        &[Mode::Extern],
    );
}

#[test]
fn buffer_readu64_bigint_and_rawlen_match_the_vm() {
    check_extern_case(
        "buffer_u64_and_rawlen",
        "\
local b = buffer.create(8)
buffer.fill(b, 0, 0xff, 8)
local u = buffer.readu64(b, 0)
print(u, typeof(u), u == 18446744073709551615)
buffer.writeu64(b, 0, 9223372036854775808, true)
local u2 = buffer.readu64(b, 0, true)
print(u2, typeof(u2), u2 == 9223372036854775808)
buffer.writeu64(b, 0, 9223372036854775807)
print(buffer.readu64(b, 0))
print(rawlen(buffer.create(7)), rawlen(buffer.fromstring(\"hello\")))
print(rawlen({ 1, 2, 3 }), rawlen(\"abcd\"))
",
        Expect::SameAsVm,
    );
}

#[test]
fn numeric_for_loop_branches_on_step_sign() {
    check_extern_case(
        "numeric_for_step_sign",
        "\
local out = {}
for i = 1, 5, 2 do
    out[#out + 1] = i
end
for i = 5, 1, -2 do
    out[#out + 1] = i
end
local function run_step(a, b, s)
    local sum = 0
    for i = a, b, s do
        sum += i
    end
    return sum
end
print(table.concat(out, \",\"))
print(run_step(1, 5, 1), run_step(5, 1, -1), run_step(5, 1, 1), run_step(1, 5, -1))
local big = 9223372036854775808
local big_out = {}
for i = big, big + 2, 1 do
    big_out[#big_out + 1] = tostring(i)
end
for i = big + 2, big, -1 do
    big_out[#big_out + 1] = tostring(i)
end
print(table.concat(big_out, \",\"))
",
        Expect::SameAsVm,
    );
}

#[test]
fn direct_calls_match_vm_across_recursion_closures_arity_and_reassignment() {
    check_extern_case(
        "direct_calls_parity",
        "\
local function fib(k)
    if k < 2 then return k end
    return fib(k - 1) + fib(k - 2)
end
print(fib(15))

-- Recursive closure factory capturing distinct environments.
local function make_adder(base)
    local function add(n)
        if n <= 0 then return base end
        return add(n - 1) + 1
    end
    return add
end
local a10 = make_adder(10)
local a20 = make_adder(20)
print(a10(4), a20(4))

-- Arity mismatch (missing args become nil, surplus args still evaluate) and extra result slots.
local side = 0
local function bump()
    side += 1
    return side
end
local function pair_sum(a, b)
    return (a ?? 100) + (b ?? 200)
end
local r1, r2 = pair_sum(5)
local r3 = pair_sum(1, 2, bump())
print(r1, r2, r3, side)

-- Reassigned function and upvalue mutation must stay dynamic.
local f = function(x) return x + 1 end
f = function(x) return x * 10 end
print(f(3))

local g = function(x) return x + 1 end
local function swap_g()
    g = function(x) return x + 50 end
end
swap_g()
print(g(3))

-- Indirect call through pcall still uses the generic wrapper.
local ok, val = pcall(fib, 10)
print(ok, val)
",
        Expect::SameAsVm,
    );
}
