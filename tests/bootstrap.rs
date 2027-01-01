//! Bootstraps the self-hosted compiler in `bootstrap/` and checks that it
//! compiles itself exactly like the Rust compiler does.
//!
//! - Stage 1: `neyuki compile` (the Rust compiler) compiles every `.nyk`
//!   file under `bootstrap/` into `stage1/`. `stage1/compiler.nykb` is the
//!   self-hosted compiler as bytecode.
//! - Stage 2: `stage1/compiler.nykb` compiles the same files into `stage2/`.
//!   `stage2/compiler.nykb` is `compiler_stage2.nykb` from the roadmap.
//!
//! Every Stage 2 file must equal its Stage 1 file byte for byte. Both stages
//! run from `bootstrap/` with the same relative paths, because the source path
//! ends up in the bytecode as the chunk name. `stage1/` holds no `.nyk` files,
//! so the compiler's `require`s load the Stage 1 bytecode (the entry script's
//! directory is searched first).
//!
//! Compiling its own source only covers the syntax the compiler uses itself, so
//! the Stage 1 compiler also compiles every script in `tests/` and `examples/`,
//! which must match the Rust compiler as well.
//!
//! Both compilers compile the programs in `tests/fixtures/sema/`, some of
//! which they must reject, and must agree on the exit status, the report they
//! print and the bytecode.
//!
//! It also runs the Neyuki tests in `bootstrap/tests/`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};

fn neyuki() -> Command {
    Command::new(env!("CARGO_BIN_EXE_neyuki"))
}

fn bootstrap_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("bootstrap")
}

/// Every `.nyk` file under `dir`, relative to it, with `/` separators.
fn sources(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|e| e.expect("directory entry"))
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_dir() {
            sources(&path, &format!("{prefix}{name}/"), out);
        } else if name.ends_with(".nyk") {
            out.push(format!("{prefix}{name}"));
        }
    }
}

/// Runs `cmd` from `bootstrap/` and panics with its output if it fails.
fn run(mut cmd: Command, what: &str) {
    let out = cmd
        .current_dir(bootstrap_dir())
        .output()
        .unwrap_or_else(|e| panic!("{what}: cannot run neyuki: {e}"));
    assert!(
        out.status.success(),
        "{what} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Calls `f` on every item, spread over the available cores.
fn parallel<T: Sync>(items: &[T], f: impl Fn(&T) + Sync) {
    let next = Mutex::new(0usize);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..threads.min(items.len()) {
            s.spawn(|| {
                loop {
                    let i = {
                        let mut next = next.lock().unwrap();
                        let i = *next;
                        *next += 1;
                        i
                    };
                    let Some(item) = items.get(i) else { break };
                    f(item);
                }
            });
        }
    });
}

/// The files under `bootstrap/` and the directory Stage 1 is in.
struct Stage1 {
    files: Vec<String>,
    work: PathBuf,
}

fn output(stage: &Path, file: &str) -> PathBuf {
    stage.join(format!("{file}b"))
}

fn create_parents(stage: &Path, files: &[String]) {
    for file in files {
        std::fs::create_dir_all(output(stage, file).parent().unwrap()).unwrap();
    }
}

/// Compiles every file under `bootstrap/` with the Rust compiler, once for all
/// tests here.
fn stage1() -> &'static Stage1 {
    static STAGE1: OnceLock<Stage1> = OnceLock::new();
    STAGE1.get_or_init(|| {
        let mut files = Vec::new();
        sources(&bootstrap_dir(), "", &mut files);
        assert!(
            files.iter().any(|f| f == "compiler.nyk"),
            "bootstrap/compiler.nyk is missing"
        );
        // Reused by the next run, so nothing piles up in the temp directory.
        let work = Path::new(env!("CARGO_TARGET_TMPDIR")).join("bootstrap");
        let _ = std::fs::remove_dir_all(&work);
        let stage1 = work.join("stage1");
        create_parents(&stage1, &files);
        parallel(&files, |file| {
            compile_with_rust(file, &output(&stage1, file));
        });
        Stage1 { files, work }
    })
}

fn compile_with_rust(file: &str, out: &Path) {
    let mut cmd = neyuki();
    cmd.arg("compile").arg(file).arg(out);
    run(cmd, &format!("the Rust compiler ({file})"));
}

/// Compiles `file` with the self-hosted compiler from Stage 1.
fn compile_self_hosted(file: &str, out: &Path) {
    let mut cmd = neyuki();
    cmd.arg(output(&stage1().work.join("stage1"), "compiler.nyk"))
        .arg(file)
        .arg(out);
    run(cmd, &format!("the self-hosted compiler ({file})"));
}

fn assert_same(files: &[String], rust: &Path, self_hosted: &Path) {
    let differ: Vec<&String> = files
        .iter()
        .filter(|file| {
            std::fs::read(output(rust, file)).unwrap()
                != std::fs::read(output(self_hosted, file)).unwrap()
        })
        .collect();
    assert!(
        differ.is_empty(),
        "the self-hosted compiler's bytecode differs from the Rust compiler's for: {differ:?} \
         (outputs kept in {} and {}). After a change to the Rust parser or compiler, port it to \
         bootstrap/.",
        rust.display(),
        self_hosted.display()
    );
}

#[test]
fn stage2_equals_stage1() {
    let Stage1 { files, work } = stage1();
    let stage2 = work.join("stage2");
    create_parents(&stage2, files);
    parallel(files, |file| {
        compile_self_hosted(file, &output(&stage2, file))
    });
    assert_same(files, &work.join("stage1"), &stage2);
}

#[test]
fn scripts_compile_like_the_rust_compiler() {
    let work = &stage1().work;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut names = Vec::new();
    for dir in ["tests", "examples"] {
        sources(&root.join(dir), &format!("{dir}/"), &mut names);
    }
    // Some of these fixtures are meant to be rejected; see
    // `errors_are_reported_like_the_rust_compiler`.
    names.retain(|name| !name.starts_with(SEMA_FIXTURES));

    // One script that uses every bundled module through `--!importall`, so the
    // self-hosted compiler's list of them cannot fall behind `lib/`.
    let mut modules = Vec::new();
    sources(&root.join("lib"), "", &mut modules);
    let uses: String = modules
        .iter()
        .map(|file| format!("print({})\n", file.trim_end_matches(".nyk")))
        .collect();
    let import_all = work.join("import_all.nyk");
    std::fs::write(&import_all, format!("--!importall\n{uses}")).unwrap();

    // (path to compile, name of the output)
    let mut scripts: Vec<(String, String)> = names
        .into_iter()
        .map(|name| (format!("../{name}"), name))
        .collect();
    scripts.push((
        import_all.to_str().unwrap().to_string(),
        "import_all.nyk".to_string(),
    ));
    let outputs: Vec<String> = scripts.iter().map(|(_, name)| name.clone()).collect();

    let rust = work.join("scripts-rust");
    let self_hosted = work.join("scripts-self-hosted");
    create_parents(&rust, &outputs);
    create_parents(&self_hosted, &outputs);
    parallel(&scripts, |(path, name)| {
        compile_with_rust(path, &output(&rust, name));
        compile_self_hosted(path, &output(&self_hosted, name));
    });
    assert_same(&outputs, &rust, &self_hosted);
}

/// Where the programs both compilers must report alike are, relative to the
/// repository.
const SEMA_FIXTURES: &str = "tests/fixtures/sema/";

/// Runs `cmd` from `bootstrap/` and returns what it did, whether it failed or
/// not.
fn output_of(mut cmd: Command, what: &str) -> Output {
    cmd.current_dir(bootstrap_dir())
        .output()
        .unwrap_or_else(|e| panic!("{what}: cannot run neyuki: {e}"))
}

/// What differs between the Rust compiler's `rust` and the self-hosted
/// compiler's `self_hosted` run of `what`, if anything.
fn compare_runs(what: &str, rust: &Output, self_hosted: &Output) -> Option<String> {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let mut differences = Vec::new();
    if rust.status.code() != self_hosted.status.code() {
        differences.push(format!(
            "exit status {:?} (Rust) vs {:?} (self-hosted)",
            rust.status.code(),
            self_hosted.status.code()
        ));
    }
    if rust.stderr != self_hosted.stderr {
        differences.push(format!(
            "stderr differs\n--- Rust:\n{}\n--- self-hosted:\n{}",
            text(&rust.stderr),
            text(&self_hosted.stderr)
        ));
    }
    (!differences.is_empty()).then(|| format!("{what}: {}", differences.join("\n")))
}

/// Compiles every program in `tests/fixtures/sema/` with both compilers: the
/// exit status, the report (with its spans and snippets) and, for a program
/// that compiles, the bytecode must be the same.
#[test]
fn errors_are_reported_like_the_rust_compiler() {
    let work = &stage1().work;
    let compiler = output(&work.join("stage1"), "compiler.nyk");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut names = Vec::new();
    sources(&root.join(SEMA_FIXTURES), SEMA_FIXTURES, &mut names);
    assert!(!names.is_empty(), "no fixtures in {SEMA_FIXTURES}");

    let rust_dir = work.join("sema-rust");
    let self_hosted_dir = work.join("sema-self-hosted");
    create_parents(&rust_dir, &names);
    create_parents(&self_hosted_dir, &names);
    let failures = Mutex::new(Vec::new());
    parallel(&names, |name| {
        let path = format!("../{name}");
        let (rust_out, self_hosted_out) = (output(&rust_dir, name), output(&self_hosted_dir, name));

        let mut cmd = neyuki();
        cmd.arg("compile").arg(&path).arg(&rust_out);
        let rust = output_of(cmd, &format!("the Rust compiler ({name})"));
        let mut cmd = neyuki();
        cmd.arg(&compiler).arg(&path).arg(&self_hosted_out);
        let self_hosted = output_of(cmd, &format!("the self-hosted compiler ({name})"));
        let mut found = compare_runs(&format!("compile {name}"), &rust, &self_hosted);
        if found.is_none()
            && rust.status.success()
            && std::fs::read(&rust_out).unwrap() != std::fs::read(&self_hosted_out).unwrap()
        {
            found = Some(format!("compile {name}: the bytecode differs"));
        }

        failures.lock().unwrap().extend(found);
    });
    let failures = failures.into_inner().unwrap();
    assert!(
        failures.is_empty(),
        "the self-hosted compiler reports errors unlike the Rust one. After a change to the \
         Rust parser or diagnostics, port it to bootstrap/.\n\n{}",
        failures.join("\n\n")
    );
}

/// The Neyuki tests in `bootstrap/tests/` (lexer, parser and compiler).
#[test]
fn bootstrap_tests_pass() {
    let mut cmd = neyuki();
    cmd.arg("test");
    run(cmd, "neyuki test in bootstrap/");
}
