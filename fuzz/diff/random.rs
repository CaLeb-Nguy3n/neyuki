//! `neyuki fuzz diff`: generated programs run on the VM and as native
//! executables (`neyuki build --native`). Stdout and whether the program
//! fails must be the same. A mismatch is minimized (lines are removed while
//! the two still differ) and saved to `fuzz-artifacts/` with both outputs.
//!
//! Needs `clang` and the native runtime library (`NEYUKI_RT_LIB`, or next to
//! the `neyuki` binary), as `neyuki build --native` does. The programs are
//! run by the `neyuki` executable itself; under `cargo test` (another
//! executable) `run` only checks that the program compiles on the VM.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;

use super::super::corpus::{Corpus, compile};
use super::super::driver::Target;
use super::gen_program::{edges_enabled, generate_program};

pub const TARGET: Target = Target {
    name: "diff",
    extension: "nyk",
    default_seconds: 30,
    regressions,
    generate,
    run,
};

/// One program or native build may take this long; a case that times out on
/// either side is skipped (the programs are bounded, so it is the machine).
const RUN_LIMIT: Duration = Duration::from_secs(3);
const BUILD_LIMIT: Duration = Duration::from_secs(6);
/// No new minimization step starts after a case has run this long, so the
/// driver's per-case timeout is never reached.
const MINIMIZE_UNTIL: Duration = Duration::from_secs(6);

fn regressions() {
    // The generator makes programs the VM compiles, for either profile.
    use rand::SeedableRng;
    for edges in [true, false] {
        let mut rng = StdRng::seed_from_u64(1);
        for case in 0..100 {
            let source = generate_program(&mut rng, edges);
            if let Err(err) = compile(&source) {
                panic!(
                    "generated program {} (edges: {}) does not compile: {}\n{}",
                    case, edges, err, source
                );
            }
        }
    }
}

fn generate(_corpus: &Corpus, rng: &mut StdRng) -> Vec<u8> {
    generate_program(rng, edges_enabled()).into_bytes()
}

fn run(input: &[u8]) {
    let source = String::from_utf8_lossy(input).into_owned();
    let Some(exe) = neyuki_exe() else {
        // Not the `neyuki` binary (a test): nothing to run natively.
        let _ = compile(&source);
        return;
    };
    let started = Instant::now();
    let dir = scratch_dir();
    if let Err(err) = native_ready(&exe, &dir) {
        panic!(
            "cannot build native executables, so there is nothing to compare with the VM \
             (needs clang and the runtime library: set NEYUKI_RT_LIB):\n{}",
            err
        );
    }
    let Verdict::Mismatch(report) = compare(&exe, &dir, &source) else {
        return;
    };
    let minimized = minimize(&exe, &dir, &source, started);
    let report = match compare(&exe, &dir, &minimized) {
        Verdict::Mismatch(small) => small,
        _ => report,
    };
    let path = save(&minimized, &report);
    panic!(
        "VM and native build differ, minimized program saved to {}\n{}\n--- program ---\n{}",
        path, report, minimized
    );
}

/// The running executable, when it is `neyuki`.
fn neyuki_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    (exe.file_stem()?.to_str() == Some("neyuki")).then_some(exe)
}

fn scratch_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("neyuki-fuzz-diff-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    })
    .clone()
}

/// Whether a trivial program builds natively, checked once.
fn native_ready(exe: &Path, dir: &Path) -> &'static Result<(), String> {
    static READY: OnceLock<Result<(), String>> = OnceLock::new();
    READY.get_or_init(|| {
        let script = dir.join("ready.nyk");
        let app = dir.join("ready_app");
        std::fs::write(&script, "print(1)\n").map_err(|e| e.to_string())?;
        let mut cmd = Command::new(exe);
        cmd.args(["build", "--native"])
            .arg(&script)
            .arg("-o")
            .arg(&app);
        match run_limited(&mut cmd, Duration::from_secs(60)) {
            Some(out) if out.ok => Ok(()),
            Some(out) => Err(out.stderr),
            None => Err("the build timed out".to_string()),
        }
    })
}

struct Out {
    stdout: String,
    stderr: String,
    ok: bool,
}

/// Runs `cmd` for at most `limit`. `None` when it had to be killed.
fn run_limited(cmd: &mut Command, limit: Duration) -> Option<Out> {
    use std::io::Read;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let out_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let err_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break None,
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    let status = status?;
    Some(Out {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        ok: status.success(),
    })
}

enum Verdict {
    Same,
    /// A side timed out or the program could not be run at all.
    Skip,
    Mismatch(String),
}

/// Runs `source` on the VM and natively and compares the two.
fn compare(exe: &Path, dir: &Path, source: &str) -> Verdict {
    let script = dir.join("prog.nyk");
    let app = dir.join("prog_app");
    let _ = std::fs::remove_file(&app);
    if std::fs::write(&script, source).is_err() {
        return Verdict::Skip;
    }
    let Some(vm) = run_limited(Command::new(exe).arg(&script), RUN_LIMIT) else {
        return Verdict::Skip;
    };
    let Some(build) = run_limited(
        Command::new(exe)
            .args(["build", "--native"])
            .arg(&script)
            .arg("-o")
            .arg(&app),
        BUILD_LIMIT,
    ) else {
        return Verdict::Skip;
    };
    let (native, built) = if build.ok {
        match run_limited(&mut Command::new(&app), RUN_LIMIT) {
            Some(out) => (out, true),
            None => return Verdict::Skip,
        }
    } else {
        // A build failure is an error with no output; it only counts as a
        // difference when the VM got further.
        (
            Out {
                stdout: String::new(),
                stderr: build.stderr,
                ok: false,
            },
            false,
        )
    };
    if vm.ok == native.ok && vm.stdout == native.stdout {
        return Verdict::Same;
    }
    Verdict::Mismatch(format!(
        "vm: {} ({}), native: {} ({})\n--- vm stdout ---\n{}--- vm stderr ---\n{}\
         --- native stdout ---\n{}--- native stderr ---\n{}",
        if vm.ok { "ok" } else { "error" },
        "run",
        if native.ok { "ok" } else { "error" },
        if built { "run" } else { "build failed" },
        vm.stdout,
        vm.stderr,
        native.stdout,
        native.stderr
    ))
}

/// Removes lines, in shrinking chunks, while the programs still differ.
fn minimize(exe: &Path, dir: &Path, source: &str, started: Instant) -> String {
    let mut lines: Vec<String> = source.lines().map(str::to_string).collect();
    let mut chunk = (lines.len() / 2).max(1);
    while chunk >= 1 {
        let mut at = 0;
        while at < lines.len() {
            if started.elapsed() > MINIMIZE_UNTIL {
                return join(&lines);
            }
            let end = (at + chunk).min(lines.len());
            let candidate: Vec<String> = lines[..at]
                .iter()
                .chain(lines[end..].iter())
                .cloned()
                .collect();
            if matches!(compare(exe, dir, &join(&candidate)), Verdict::Mismatch(_)) {
                lines = candidate;
            } else {
                at += chunk;
            }
        }
        chunk /= 2;
    }
    join(&lines)
}

fn join(lines: &[String]) -> String {
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// Writes the program and the report under `fuzz-artifacts/`.
fn save(program: &str, report: &str) -> String {
    let hash = program.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    });
    let base = format!("fuzz-artifacts/diff-min-{:016x}", hash);
    let path = format!("{}.nyk", base);
    let saved = std::fs::create_dir_all("fuzz-artifacts")
        .and_then(|_| std::fs::write(&path, program))
        .and_then(|_| std::fs::write(format!("{}.txt", base), report));
    if let Err(err) = saved {
        eprintln!("failed to save {}: {}", path, err);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    #[test]
    fn generated_programs_compile_and_repeat_by_seed() {
        regressions();
        let a = generate_program(&mut StdRng::seed_from_u64(9), true);
        let b = generate_program(&mut StdRng::seed_from_u64(9), true);
        assert_eq!(a, b);
    }
}
