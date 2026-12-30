//! Checks the examples in `docs/`: every `lua` block parses, and the ones that
//! state what they print (`print(x) --> y`) print it, on the VM and, with the
//! LLVM tools, as a native build.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Examples whose output depends on the machine, the time, files or other
/// programs. They are only parsed.
const NOT_RUN: &[&str] = &[
    "reference/ffi.md",
    "reference/fs.md",
    "reference/os.md",
    "reference/task.md",
];

/// Examples of modules that native builds do not have.
const VM_ONLY: &[&str] = &["reference/test.md"];

struct Example {
    file: String,
    line: usize,
    code: String,
    /// What follows each `-->` on a line that prints.
    prints: Vec<String>,
}

fn docs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("docs")
}

fn examples() -> Vec<Example> {
    let root = docs();
    let mut files = Vec::new();
    for dir in [root.clone(), root.join("reference")] {
        for entry in std::fs::read_dir(dir).expect("read docs") {
            let path = entry.expect("docs entry").path();
            if path.extension().is_some_and(|e| e == "md") {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut out = Vec::new();
    for path in files {
        let text = std::fs::read_to_string(&path).expect("read a doc");
        let file = path
            .strip_prefix(&root)
            .expect("inside docs")
            .to_string_lossy()
            .replace('\\', "/");
        let mut current: Option<Example> = None;
        for (i, line) in text.lines().enumerate() {
            match &mut current {
                None if line.trim() == "```lua" => {
                    current = Some(Example {
                        file: file.clone(),
                        line: i + 2,
                        code: String::new(),
                        prints: Vec::new(),
                    });
                }
                None => {}
                Some(_) if line.trim() == "```" => out.extend(current.take()),
                Some(example) => {
                    example.code.push_str(line);
                    example.code.push('\n');
                    if let Some((code, result)) = line.split_once("-->")
                        && code.trim_start().starts_with("print(")
                    {
                        example.prints.push(result.trim().to_string());
                    }
                }
            }
        }
        assert!(current.is_none(), "{file}: a code block is not closed");
    }
    out
}

/// Asserts that `prints` are lines of `output`, in order.
fn assert_prints(what: &str, prints: &[String], output: &str) {
    let mut lines = output.lines().map(str::trim);
    for want in prints {
        assert!(
            lines.any(|line| line == want),
            "{what}: the documented output `{want}` is missing from:\n{output}"
        );
    }
}

/// An example may use a module that an earlier one on its page required, so
/// each gets the `require` lines before it, on its first line.
fn share_requires(examples: &mut [Example]) {
    let mut file = String::new();
    let mut requires: Vec<String> = Vec::new();
    for example in examples {
        if example.file != file {
            file.clone_from(&example.file);
            requires.clear();
        }
        let own: Vec<String> = example
            .code
            .lines()
            .filter(|l| l.starts_with("local ") && l.contains(" = require(\"@neyuki/"))
            .map(str::to_string)
            .collect();
        let missing: String = requires
            .iter()
            .filter(|l| !own.contains(l))
            .map(|l| format!("{l} "))
            .collect();
        example.code.insert_str(0, &missing);
        for line in own {
            if !requires.contains(&line) {
                requires.push(line);
            }
        }
    }
}

fn runnable() -> Vec<Example> {
    let all = examples();
    for file in NOT_RUN.iter().chain(VM_ONLY) {
        assert!(all.iter().any(|e| e.file == *file), "{file} has no example");
    }
    let mut out = all;
    share_requires(&mut out);
    out.into_iter()
        .filter(|e| !e.prints.is_empty() && !NOT_RUN.contains(&e.file.as_str()))
        .collect()
}

fn work_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).expect("create a work directory");
    dir
}

#[test]
fn every_example_parses() {
    let all = examples();
    assert!(all.len() > 80, "found only {} examples", all.len());
    let failures: Vec<String> = all
        .iter()
        .filter_map(|e| {
            let err = neyuki::compiler::parse(&e.code).err()?;
            Some(format!("docs/{}:{}: {err}", e.file, e.line))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn documented_output_is_real_on_the_vm() {
    let dir = work_dir("docs_vm");
    for (i, e) in runnable().iter().enumerate() {
        let path = dir.join(format!("example_{i}.nyk"));
        std::fs::write(&path, &e.code).expect("write an example");
        let out = Command::new(env!("CARGO_BIN_EXE_neyuki"))
            .arg(&path)
            .output()
            .expect("run an example");
        let what = format!("docs/{}:{}", e.file, e.line);
        assert!(
            out.status.success(),
            "{what} fails:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_prints(&what, &e.prints, &String::from_utf8_lossy(&out.stdout));
    }
}

#[test]
fn documented_output_is_real_in_native_builds() {
    let required = std::env::var_os("NEYUKI_REQUIRE_LLVM").is_some_and(|v| v == "1");
    let clang = std::env::var_os("NEYUKI_CLANG").unwrap_or_else(|| "clang".into());
    let has_clang = Command::new(clang)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    if !has_clang {
        assert!(!required, "NEYUKI_REQUIRE_LLVM=1 but clang does not run");
        eprintln!("skipping: clang not found");
        return;
    }
    // One program for all of them, since each build takes a while.
    let examples: Vec<Example> = runnable()
        .into_iter()
        .filter(|e| !VM_ONLY.contains(&e.file.as_str()))
        .collect();
    let mut program = String::new();
    for e in &examples {
        program.push_str(&format!(
            "do\nprint(\"=== {}:{}\")\n{}end\n",
            e.file, e.line, e.code
        ));
    }
    let dir = work_dir("docs_native");
    let source = dir.join("examples.nyk");
    let exe = dir.join(format!("examples{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&source, program).expect("write the examples");

    let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nyk_rt");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let built = Command::new(cargo)
        .args(["build", "--release", "--quiet", "--manifest-path"])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/nyk_rt/Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        .status()
        .expect("build nyk_rt");
    assert!(built.success(), "building nyk_rt failed");
    let lib = if cfg!(target_env = "msvc") {
        "nyk_rt.lib"
    } else {
        "libnyk_rt.a"
    };
    let build = Command::new(env!("CARGO_BIN_EXE_neyuki"))
        .env("NEYUKI_RT_LIB", target_dir.join("release").join(lib))
        .args(["build", "--native", "--summary", "none"])
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("build the examples");
    assert!(
        build.status.success(),
        "the native build fails:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let out = Command::new(&exe).output().expect("run the examples");
    // C's stdout ends lines with `\r\n` on Windows.
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert!(
        out.status.success(),
        "the native examples fail:\n{}\nafter:\n{stdout}",
        String::from_utf8_lossy(&out.stderr)
    );
    for e in &examples {
        let what = format!("{}:{}", e.file, e.line);
        let output = stdout
            .split("=== ")
            .find_map(|part| part.strip_prefix(what.as_str())?.strip_prefix('\n'))
            .unwrap_or_else(|| panic!("{what} did not run"));
        assert_prints(&what, &e.prints, output);
    }
}
