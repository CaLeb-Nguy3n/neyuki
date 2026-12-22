//! Runs the or, range and struct patterns of `tests/fixtures/match_patterns.txt`
//! on the VM and checks the exact output. `llvm_parity.rs` runs the same
//! program natively. The program is a `.txt` file so the `.nyk` scripts of
//! `tests/`, which the bootstrap test compiles twice, don't include it.

use std::process::Command;

const PROGRAM: &str = include_str!("fixtures/match_patterns.txt");
const OUTPUT: &str = include_str!("fixtures/match_patterns.out");

fn run(name: &str, source: &str) -> (bool, String, String) {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("match_patterns");
    std::fs::create_dir_all(&dir).expect("create dir");
    let path = dir.join(name);
    std::fs::write(&path, source).expect("write script");
    let out = Command::new(env!("CARGO_BIN_EXE_neyuki"))
        .arg(&path)
        .output()
        .expect("run neyuki");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn or_range_and_struct_patterns_match_on_the_vm() {
    let (ok, stdout, stderr) = run("patterns.nyk", PROGRAM);
    assert!(ok, "{stderr}");
    assert_eq!(stdout, OUTPUT.replace("\r\n", "\n").replace("\\t", "\t"));
}

#[test]
fn alternatives_that_bind_different_names_are_an_error() {
    let source = "enum E { A(x), B }\nmatch E.B {\ncase E.A(x) | E.B: print(1)\n}\n";
    let (ok, _, stderr) = run("or_names.nyk", source);
    assert!(!ok);
    assert!(stderr.contains("same names"), "{stderr}");
}

#[test]
fn a_range_is_not_a_concatenation() {
    let source = "match \"13\" {\ncase 1..3: print(\"range\")\ndefault: print(\"no\")\n}\nmatch 3 {\ncase 1 | 2: print(\"or\")\ndefault: print(\"no\")\n}\n";
    let (ok, stdout, stderr) = run("range_concat.nyk", source);
    assert!(ok, "{stderr}");
    assert_eq!(stdout, "no\nno\n");
}
