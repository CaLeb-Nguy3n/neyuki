//! The command lines of `neyuki emit-llvm` and `neyuki build --native`, and
//! the native build: emit IR for the external runtime, compile it to an
//! object file with clang and link that with `libnyk_rt.a` (see
//! `crates/nyk_rt`) through clang's system linker.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::compiler::OptLevel;
use crate::compiler::llvm::debug;
use crate::compiler::llvm::runtime::ABI_SYMBOL;
use crate::compiler::llvm::summary::{Node, Progress, Status, SummaryMode, format_size, render};
use crate::compiler::llvm::{
    Asset, LlvmOptions, ModuleUnit, NativeUnit, RuntimeMode, TargetSpec, emit_llvm_program,
    project, rtlib,
    target::{clang_path, validate_triple},
};
use crate::compiler::mir::MirBody;

pub const EMIT_USAGE: &str = "\
Usage: neyuki emit-llvm [-O0|-O1] [--runtime=builtin|extern] [--target <triple>] <file|project> [out.ll]

  <project>          a directory with a neyuki.toml (or a main.nyk): the entry
                     script and every module it requires are emitted together

  --runtime=builtin  define stub runtime functions in the module, so lli and
                     clang can run it on its own (default)
  --runtime=extern   only declare them, for linking with libnyk_rt
  --target <triple>  the target triple (default: the host's, from clang)";

pub const BUILD_USAGE: &str = "\
Usage: neyuki build --native [-O0|-O1] [--target <triple>] [--rt-lib <path>] [--asset <path>]...
                             [--summary all|failures|none] [<file|project>] [-o <out>]

Compiles a script, or a project (a directory with a neyuki.toml, by default
the working directory), to a native executable through LLVM: every module
the entry script requires with a constant string is compiled in, every
project file under the constant start of a built name (require(`dir/{x}`))
too, the libraries of the native packages it requires (for the target)
are embedded, and so are
the standard libraries math, string, table, buffer, os, coroutine, task, bit, utf8, json,
@neyuki/io, @neyuki/fs, @neyuki/net, @neyuki/crypto, @neyuki/http, @neyuki/toml, @neyuki/csv,
@neyuki/yaml and @neyuki/ffi. The project's assets ([app] assets in neyuki.toml, else the
assets directory if there is one, plus every --asset) are embedded in the
executable, where fs.read and fs.readBuffer find them.

clang compiles the IR and links it with the runtime library libnyk_rt.a.
That library is found with --rt-lib, else $NEYUKI_RT_LIB, else next to the
neyuki executable, where releases have it, else where this puts it:
  neyuki target add <triple>
clang is $NEYUKI_CLANG, else clang on PATH.

  --summary <when>   print the build summary (a tree of the steps, what
                     each did and how long it took) always (all, the
                     default), only when the build fails, or never";

/// Parsed `emit-llvm` / `build --native` arguments.
#[derive(Debug, Default)]
struct Args {
    opt_level: OptLevel,
    runtime: RuntimeMode,
    target: Option<String>,
    rt_lib: Option<PathBuf>,
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    /// `--asset`s, embedded besides the project's own.
    assets: Vec<String>,
    summary: SummaryMode,
}

/// Reads `--name value` or `--name=value` at `args[*idx]`, advancing past it.
fn flag_value(args: &[String], idx: &mut usize, name: &str) -> Result<Option<String>, String> {
    let arg = &args[*idx];
    if let Some(value) = arg.strip_prefix(name).and_then(|v| v.strip_prefix('=')) {
        return Ok(Some(value.to_string()));
    }
    if arg != name {
        return Ok(None);
    }
    *idx += 1;
    args.get(*idx)
        .cloned()
        .map(Some)
        .ok_or_else(|| format!("{} expects a value", name))
}

fn parse_args(args: &[String], native: bool) -> Result<Args, String> {
    let usage = if native { BUILD_USAGE } else { EMIT_USAGE };
    let mut parsed = Args::default();
    let mut idx = 0;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "-O0" {
            parsed.opt_level = OptLevel::O0;
        } else if arg == "-O1" {
            parsed.opt_level = OptLevel::O1;
        } else if native && arg == "--native" {
            // The caller dispatched on it already.
        } else if let Some(target) = flag_value(args, &mut idx, "--target")? {
            validate_triple(&target)?;
            parsed.target = Some(target);
        } else if !native && let Some(runtime) = flag_value(args, &mut idx, "--runtime")? {
            parsed.runtime = match runtime.as_str() {
                "builtin" => RuntimeMode::Builtin,
                "extern" => RuntimeMode::Extern,
                other => {
                    return Err(format!(
                        "unknown runtime '{}' (expected builtin or extern)\n\n{}",
                        other, usage
                    ));
                }
            };
        } else if native && let Some(path) = flag_value(args, &mut idx, "--rt-lib")? {
            parsed.rt_lib = Some(path.into());
        } else if native && let Some(path) = flag_value(args, &mut idx, "--asset")? {
            parsed.assets.push(path);
        } else if native && let Some(when) = flag_value(args, &mut idx, "--summary")? {
            parsed.summary = SummaryMode::parse(&when).ok_or_else(|| {
                format!(
                    "unknown summary '{}' (expected all, failures or none)\n\n{}",
                    when, usage
                )
            })?;
        } else if native && (arg == "-o" || arg == "--out") {
            idx += 1;
            let out = args
                .get(idx)
                .ok_or_else(|| format!("{} expects a value\n\n{}", arg, usage))?;
            parsed.output = Some(out.into());
        } else if arg == "-h" || arg == "--help" {
            return Err(usage.to_string());
        } else if arg.starts_with('-') {
            return Err(format!("unknown option '{}'\n\n{}", arg, usage));
        } else if parsed.input.is_none() {
            parsed.input = Some(arg.into());
        } else if !native && parsed.output.is_none() {
            parsed.output = Some(arg.into());
        } else {
            return Err(format!("unexpected argument '{}'\n\n{}", arg, usage));
        }
        idx += 1;
    }
    if native {
        parsed.runtime = RuntimeMode::Extern;
        // Like `neyuki build`, the project is the working directory by default.
        parsed.input.get_or_insert_with(|| PathBuf::from("."));
    }
    if parsed.input.is_none() {
        return Err(usage.to_string());
    }
    Ok(parsed)
}

/// Compiles the input of `args`, a script or a project (see
/// [`project::entry_of`]) with every module it requires, to textual IR.
fn emit(args: &Args) -> Result<(String, TargetSpec), String> {
    let input = args.input.as_deref().unwrap_or(Path::new("."));
    let entry = project::entry_of(input)?;
    let target = TargetSpec::resolve(args.target.as_deref());
    let native_target = crate::pkg::native::target_of_triple(&target.triple);
    let project = project::load(&entry, args.opt_level, native_target.as_deref())?;
    for warning in &project.warnings {
        eprintln!("warning: {}", warning);
    }
    let llvm_options = LlvmOptions {
        runtime: args.runtime,
        target: Some(target.clone()),
        debug: false,
    };
    let units: Vec<ModuleUnit> = project
        .modules
        .iter()
        .map(|module| ModuleUnit {
            program: &module.program,
            file: &module.shown,
            names: &module.names,
            paths: &module.paths,
        })
        .collect();
    let natives = native_units(&project);
    let ll = emit_llvm_program(&units, &[], &natives, args.opt_level, &llvm_options);
    Ok((ll, target))
}

/// The native packages' libraries of `project`, to embed.
fn native_units(project: &project::Project) -> Vec<NativeUnit<'_>> {
    project
        .natives
        .iter()
        .map(|native| NativeUnit {
            names: &native.names,
            package: &native.package,
            file_name: native
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("library"),
            data: &native.data,
        })
        .collect()
}

/// `neyuki emit-llvm`. Errors are returned as the text to print.
pub fn emit_cli(args: &[String]) -> Result<(), String> {
    let args = parse_args(args, false)?;
    let (ll, _) = emit(&args)?;
    let input = args.input.as_deref().unwrap_or(Path::new("")).display();
    match &args.output {
        Some(out) => {
            std::fs::write(out, &ll)
                .map_err(|err| format!("failed to write LLVM IR to {}: {}", out.display(), err))?;
            println!(
                "emitted {} -> {} ({} bytes)",
                input,
                out.display(),
                ll.len()
            );
        }
        None => print!("{}", ll),
    }
    Ok(())
}

/// The system libraries the Rust standard library inside `libnyk_rt.a`
/// needs, as `cargo rustc --release --manifest-path crates/nyk_rt/Cargo.toml
/// -- --print native-static-libs` reports them for `triple`, or
/// `$NEYUKI_RT_NATIVE_LIBS` (separated by spaces) when set. On ELF targets
/// (Linux, musl, Android), `-lssl -lcrypto` are only linked when `uses_tls`
/// is true (`@neyuki/net` or `@neyuki/http`), and `-Wl,--gc-sections` drops
/// the unreferenced TLS code from `libnyk_rt.a` on all other builds.
fn native_libs(triple: &str, uses_tls: bool) -> Vec<String> {
    if let Ok(libs) = std::env::var("NEYUKI_RT_NATIVE_LIBS") {
        return libs.split_whitespace().map(str::to_string).collect();
    }
    let libs: Vec<&str> = if triple.contains("apple") {
        vec![
            "-lSystem",
            "-lc",
            "-lm",
            "-framework",
            "Security",
            "-framework",
            "CoreFoundation",
        ]
    } else if triple.contains("windows") && triple.contains("gnu") {
        vec![
            "-lkernel32",
            "-ladvapi32",
            "-lntdll",
            "-luserenv",
            "-lws2_32",
            "-ldbghelp",
            "-lsynchronization",
            "-lbcrypt",
            "-lsecur32",
            "-lcrypt32",
            "-lncrypt",
            "-lmingwex",
            "-lmsvcrt",
        ]
    } else if triple.contains("windows") {
        vec![
            "-lkernel32",
            "-ladvapi32",
            "-lntdll",
            "-luserenv",
            "-lws2_32",
            "-ldbghelp",
            "-lsynchronization",
            "-lbcrypt",
            "-lsecur32",
            "-lcrypt32",
            "-lncrypt",
        ]
    } else if triple.contains("android") {
        let mut list = vec!["-Wl,--gc-sections"];
        if uses_tls {
            list.extend(["-lssl", "-lcrypto"]);
        }
        list.extend(["-ldl", "-llog", "-lm", "-lc"]);
        list
    } else if triple.contains("musl") {
        let mut list = vec!["-Wl,--gc-sections"];
        if uses_tls {
            list.extend(["-lssl", "-lcrypto"]);
        }
        list.extend(["-lc", "-lm"]);
        list
    } else {
        let mut list = vec!["-Wl,--gc-sections"];
        if uses_tls {
            list.extend(["-lssl", "-lcrypto"]);
        }
        list.extend([
            "-lgcc_s",
            "-lutil",
            "-lrt",
            "-lpthread",
            "-lm",
            "-ldl",
            "-lc",
        ]);
        list
    };
    libs.into_iter().map(str::to_string).collect()
}

/// Finds `libnyk_rt.a` (`nyk_rt.lib` for msvc): `--rt-lib`, else
/// `$NEYUKI_RT_LIB`, else next to the running `neyuki` (in a directory named
/// after the target when cross-compiling), else where `neyuki target add`
/// puts it.
fn find_rt_lib(
    explicit: Option<&Path>,
    triple: &str,
    explicit_target: bool,
) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(path) = std::env::var_os("NEYUKI_RT_LIB") {
        return Ok(path.into());
    }
    let name = rtlib::lib_name(triple);
    let release_triple = rtlib::release_triple(triple);
    let cross = explicit_target
        && release_triple != rtlib::release_triple(&TargetSpec::resolve(None).triple);
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        if cross {
            candidates.push(dir.join(triple).join(name));
            candidates.push(dir.join(&release_triple).join(name));
        } else {
            candidates.push(dir.join(name));
        }
    }
    candidates.extend(rtlib::installed_path(triple));
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            format!(
                "cannot find the runtime library {} for target '{}'\n\
                 download it with: neyuki target add {}\n\
                 or, for a neyuki built from a clone, build it there with:\n  \
                 {}\n\
                 and pass it with --rt-lib or NEYUKI_RT_LIB",
                name,
                triple,
                release_triple,
                build_rt_command(cross.then_some(release_triple.as_str()))
            )
        })
}

/// The command that builds the runtime library in a clone of Neyuki, for
/// `target` when cross-compiling.
fn build_rt_command(target: Option<&str>) -> String {
    let mut command = "cargo build --release --manifest-path crates/nyk_rt/Cargo.toml".to_string();
    if let Some(target) = target {
        command.push_str(" --target ");
        command.push_str(target);
    }
    command
}

/// `err` of linking with `rt_lib`, explained when the cause is that the
/// library has another ABI version (see [`ABI_SYMBOL`]).
fn explain_link_error(err: String, rt_lib: &Path, target: Option<&str>) -> String {
    if !err.contains(ABI_SYMBOL) {
        return err;
    }
    format!(
        "{}\n\
         the runtime library {} does not match this neyuki\n\
         use the one of the same release, or, for a neyuki built from a clone, build it there with:\n  \
         {}\n\
         and pass it with --rt-lib or NEYUKI_RT_LIB",
        err,
        rt_lib.display(),
        build_rt_command(target)
    )
}

/// Prefixes relative paths starting with `-` with `./` so clang does not
/// interpret them as command-line options.
fn safe_clang_path(path: &Path) -> PathBuf {
    if path.is_relative() && path.as_os_str().to_string_lossy().starts_with('-') {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// Creates a private, uniquely named temporary working directory using
/// exclusive `mkdir` (mode `0o700` on Unix) so pre-existing symlinks cannot be
/// followed.
fn create_work_dir() -> Result<PathBuf, String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    let pid = std::process::id();
    let mut last_err = None;
    for _ in 0..64 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let work = base.join(format!("neyuki-native-{}-{}-{}", pid, nanos, seq));
        let created = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new().mode(0o700).create(&work)
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir(&work)
            }
        };
        match created {
            Ok(()) => return Ok(work),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => {
                return Err(format!("failed to create {}: {}", work.display(), err));
            }
        }
    }
    Err(format!(
        "failed to create temporary directory in {}: {}",
        base.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "too many collisions".to_string())
    ))
}

/// Runs `cmd`, turning a failure into an error naming `what`.
fn run_tool(mut cmd: Command, what: &str) -> Result<(), String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd
        .output()
        .map_err(|err| format!("failed to run {} ({}): {}", program, what, err))?;
    if !out.status.success() {
        // MSVC's link.exe reports unresolved symbols on stdout, and clang
        // passes that through, so both streams are part of the error.
        let mut msg = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr = stderr.trim_end();
        if !stderr.is_empty() {
            if !msg.is_empty() {
                msg.push('\n');
            }
            msg.push_str(stderr);
        }
        return Err(format!("{} failed ({}):\n{}", program, what, msg));
    }
    Ok(())
}

/// The number of functions in `body`, its own included.
fn count_functions(body: &MirBody) -> usize {
    1 + body.functions.iter().map(count_functions).sum::<usize>()
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", n, if n == 1 { one } else { many })
}

/// The project directory of a native build: the directory given, or the
/// one the entry script is in.
fn project_root(input: &Path, entry: &Path) -> PathBuf {
    if input.is_dir() {
        return input.to_path_buf();
    }
    match entry.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The assets of the project at `root` (see `collect_assets`), read.
fn load_assets(root: &Path, extra: &[String]) -> Result<Vec<Asset>, String> {
    let manifest_path = root.join("neyuki.toml");
    let listed = if manifest_path.is_file() {
        let text = std::fs::read_to_string(&manifest_path)
            .map_err(|err| format!("cannot read {}: {}", manifest_path.display(), err))?;
        crate::pkg::PackageManifest::parse(&text)
            .map_err(|err| format!("{}: {}", manifest_path.display(), err))?
            .app
            .assets
    } else {
        None
    };
    let files = crate::app::build::collect_assets(root, listed.as_deref(), extra)?;
    files
        .into_iter()
        .map(|(path, disk)| {
            let data = std::fs::read(&disk)
                .map_err(|err| format!("cannot read {}: {}", disk.display(), err))?;
            Ok(Asset { path, data })
        })
        .collect()
}

/// The steps of a native build, which the summary shows as a tree.
struct Steps {
    resolve: Node,
    assets: Node,
    emit: Node,
    runtime: Node,
    compile: Node,
    link: Node,
}

impl Steps {
    const COUNT: usize = 6;

    /// The tree: `install` needs the link, which needs the object file and
    /// the runtime; the object file needs the IR, which needs the modules
    /// and the assets.
    fn into_tree(self, install: Node) -> Node {
        let emit = self.emit.with_children(vec![self.resolve, self.assets]);
        let compile = self.compile.with_children(vec![emit]);
        let link = self.link.with_children(vec![compile, self.runtime]);
        install.with_children(vec![link])
    }
}

/// Runs the steps of `neyuki build --native` in order, recording each in
/// `steps`, and returns the warnings to print.
fn run_native_build(
    args: &Args,
    input: &Path,
    output: &Path,
    target: &TargetSpec,
    steps: &mut Steps,
    progress: &mut Progress,
) -> Result<Vec<String>, String> {
    let project = progress.run(&mut steps.resolve, || {
        let entry = project::entry_of(input)?;
        let native_target = crate::pkg::native::target_of_triple(&target.triple);
        let project = project::load(&entry, args.opt_level, native_target.as_deref())?;
        let root = project_root(input, &entry);
        let notes = project
            .modules
            .iter()
            .map(|module| {
                let name = if module.bundled {
                    module.path.display().to_string()
                } else {
                    module
                        .path
                        .strip_prefix(&root)
                        .unwrap_or(&module.path)
                        .display()
                        .to_string()
                };
                let functions = plural(
                    count_functions(&module.program.main),
                    "function",
                    "functions",
                );
                let detail = if module.bundled {
                    format!("bundled, {}", functions)
                } else {
                    functions
                };
                Node::note(name, detail)
            })
            .chain(project.natives.iter().map(|native| {
                Node::note(
                    &native.package,
                    format!(
                        "native library {}, {}",
                        native
                            .path
                            .file_name()
                            .map(|name| name.to_string_lossy())
                            .unwrap_or_default(),
                        format_size(native.data.len() as u64)
                    ),
                )
            }))
            .collect();
        let detail = plural(project.modules.len(), "module", "modules");
        Ok(((project, root, notes), detail))
    });
    let (project, root, notes) = project?;
    steps.resolve.children = notes;

    let assets = progress.run(&mut steps.assets, || {
        let assets = load_assets(&root, &args.assets)?;
        let bytes: u64 = assets.iter().map(|a| a.data.len() as u64).sum();
        let detail = if assets.is_empty() {
            "none".to_string()
        } else {
            format!(
                "{}, {}",
                plural(assets.len(), "file", "files"),
                format_size(bytes)
            )
        };
        Ok((assets, detail))
    })?;
    const SHOWN: usize = 8;
    steps.assets.children = assets
        .iter()
        .take(SHOWN)
        .map(|a| Node::note(&a.path, format_size(a.data.len() as u64)))
        .collect();
    if assets.len() > SHOWN {
        steps
            .assets
            .children
            .push(Node::note(format!("... {} more", assets.len() - SHOWN), ""));
    }

    let (ll, uses_tls) = progress.run(&mut steps.emit, || {
        let units: Vec<ModuleUnit> = project
            .modules
            .iter()
            .map(|module| ModuleUnit {
                program: &module.program,
                file: &module.shown,
                names: &module.names,
                paths: &module.paths,
            })
            .collect();
        let (init_net, init_http) = crate::compiler::llvm::emit::tls_modules(&units);
        let options = LlvmOptions {
            runtime: RuntimeMode::Extern,
            target: Some(target.clone()),
            debug: debug::is_supported(&target.triple),
        };
        let natives = native_units(&project);
        let ll = emit_llvm_program(&units, &assets, &natives, args.opt_level, &options);
        let functions: usize = project
            .modules
            .iter()
            .map(|m| count_functions(&m.program.main))
            .sum();
        let detail = format!(
            "{}, {}, {}",
            target.triple,
            plural(functions, "function", "functions"),
            format_size(ll.len() as u64)
        );
        Ok(((ll, init_net || init_http), detail))
    })?;

    let rt_lib = progress.run(&mut steps.runtime, || {
        let rt_lib = find_rt_lib(
            args.rt_lib.as_deref(),
            &target.triple,
            args.target.is_some(),
        )?;
        let detail = rt_lib.display().to_string();
        Ok((rt_lib, detail))
    })?;

    let work = create_work_dir()?;
    let result = (|| {
        let ll_path = work.join("module.ll");
        let obj_path = work.join("module.o");
        // The same `-target` as the module's triple, so clang has nothing to
        // override.
        let clang_opt = match args.opt_level {
            OptLevel::O0 => "-O0",
            OptLevel::O1 => "-O2",
        };
        progress.run(&mut steps.compile, || {
            std::fs::write(&ll_path, &ll)
                .map_err(|err| format!("failed to write {}: {}", ll_path.display(), err))?;
            let mut compile = Command::new(clang_path());
            compile
                .arg("-target")
                .arg(&target.triple)
                .arg(clang_opt)
                .arg("-c")
                .arg(&ll_path)
                .arg("-o")
                .arg(&obj_path);
            run_tool(compile, "compiling the LLVM IR")?;
            let size = std::fs::metadata(&obj_path).map_or(0, |m| m.len());
            Ok(((), format!("clang {}, {}", clang_opt, format_size(size))))
        })?;

        progress.run(&mut steps.link, || {
            let mut link = Command::new(clang_path());
            link.arg("-target")
                .arg(&target.triple)
                .arg(&obj_path)
                .arg(safe_clang_path(&rt_lib))
                .args(native_libs(&target.triple, uses_tls))
                .arg("-o")
                .arg(safe_clang_path(output));
            run_tool(link, "linking with the runtime").map_err(|err| {
                let triple = args.target.as_deref().map(rtlib::release_triple);
                explain_link_error(err, &rt_lib, triple.as_deref())
            })?;
            let size = std::fs::metadata(output).map_or(0, |m| m.len());
            Ok(((), format_size(size)))
        })
    })();
    let _ = std::fs::remove_dir_all(&work);
    result.map(|()| project.warnings)
}

/// `neyuki build --native`: compiles the script to an executable and
/// returns its path, printing the build summary (see `summary.rs`) to
/// stderr.
pub fn build_native_cli(args: &[String]) -> Result<PathBuf, String> {
    let args = parse_args(args, true)?;
    let input = args.input.clone().unwrap_or_else(|| PathBuf::from("."));
    let target = TargetSpec::resolve(args.target.as_deref());

    // A script is named after its file, a project after its directory.
    let named = if input.is_dir() {
        std::fs::canonicalize(&input)
            .ok()
            .and_then(|dir| dir.file_name().map(|n| n.to_os_string()))
    } else {
        input.file_stem().map(|n| n.to_os_string())
    };
    let stem = named
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".to_string());
    let output = args.output.clone().unwrap_or_else(|| {
        let exe = if target.triple.contains("windows") {
            format!("{}.exe", stem)
        } else {
            stem.clone()
        };
        PathBuf::from(exe)
    });

    // The steps and intermediate files are named after the executable.
    let stem = output
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or(stem);
    let mut steps = Steps {
        resolve: Node::step("resolve modules"),
        assets: Node::step("embed assets"),
        emit: Node::step("emit LLVM IR"),
        runtime: Node::step("runtime"),
        compile: Node::step(format!("compile {}.o", stem)),
        link: Node::step(format!("link {}", stem)),
    };
    let mut progress = Progress::new(Steps::COUNT, args.summary != SummaryMode::None);
    let result = run_native_build(&args, &input, &output, &target, &mut steps, &mut progress);
    progress.finish();

    let mut install = Node::step(format!("install {}", output.display()));
    if result.is_ok() {
        install.status = Some(Status::Success);
    }
    let mut tree = steps.into_tree(install);
    let failed = tree.propagate_failures();
    if let Ok(warnings) = &result {
        for warning in warnings {
            eprintln!("warning: {}", warning);
        }
    }
    let show = match args.summary {
        SummaryMode::All => true,
        SummaryMode::Failures => failed,
        SummaryMode::None => false,
    };
    if show {
        eprint!("{}", render(&tree, progress.color()));
    }
    result.map(|_| output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn test_parse_emit_args() {
        let args = parse_args(
            &strings(&[
                "-O0",
                "--runtime=extern",
                "--target",
                "x86_64-pc-linux-gnu",
                "a.nyk",
                "a.ll",
            ]),
            false,
        )
        .expect("valid arguments");
        assert_eq!(args.opt_level, OptLevel::O0);
        assert_eq!(args.runtime, RuntimeMode::Extern);
        assert_eq!(args.target.as_deref(), Some("x86_64-pc-linux-gnu"));
        assert_eq!(args.input.as_deref(), Some(Path::new("a.nyk")));
        assert_eq!(args.output.as_deref(), Some(Path::new("a.ll")));

        let args = parse_args(&strings(&["a.nyk"]), false).expect("valid arguments");
        assert_eq!(args.runtime, RuntimeMode::Builtin);
        assert_eq!(args.target, None);

        assert!(parse_args(&strings(&["--runtime=wasm", "a.nyk"]), false).is_err());
        assert!(parse_args(&strings(&["--rt-lib", "x", "a.nyk"]), false).is_err());
        assert!(parse_args(&strings(&[]), false).is_err());
    }

    #[test]
    fn test_parse_build_native_args() {
        let args = parse_args(
            &strings(&[
                "--native",
                "app.nyk",
                "-o",
                "out/app",
                "--rt-lib=lib.a",
                "--target=aarch64-apple-darwin",
            ]),
            true,
        )
        .expect("valid arguments");
        assert_eq!(args.runtime, RuntimeMode::Extern);
        assert_eq!(args.input.as_deref(), Some(Path::new("app.nyk")));
        assert_eq!(args.output.as_deref(), Some(Path::new("out/app")));
        assert_eq!(args.rt_lib.as_deref(), Some(Path::new("lib.a")));
        assert_eq!(args.target.as_deref(), Some("aarch64-apple-darwin"));
        assert!(parse_args(&strings(&["--native", "a.nyk", "b.nyk"]), true).is_err());
        // The project is the working directory unless one is named.
        let args = parse_args(&strings(&["--native"]), true).expect("valid arguments");
        assert_eq!(args.input.as_deref(), Some(Path::new(".")));
        assert!(parse_args(&strings(&["--native", "--runtime=builtin", "a.nyk"]), true).is_err());
        assert!(parse_args(&strings(&["--native", "--target=bad\"x", "a.nyk"]), true).is_err());
    }

    #[test]
    fn test_safe_clang_path_and_target_libs() {
        assert_eq!(
            safe_clang_path(Path::new("-Wl,--evil")),
            PathBuf::from("./-Wl,--evil")
        );
        assert_eq!(safe_clang_path(Path::new("lib.a")), PathBuf::from("lib.a"));
        assert_eq!(
            safe_clang_path(Path::new("/abs/-lib.a")),
            PathBuf::from("/abs/-lib.a")
        );

        let android = native_libs("aarch64-linux-android", false);
        assert!(!android.iter().any(|l| l == "-lpthread" || l == "-lrt"));
        assert!(!android.iter().any(|l| l == "-lssl" || l == "-lcrypto"));
        assert!(android.iter().any(|l| l == "-lc"));

        let musl = native_libs("x86_64-unknown-linux-musl", false);
        assert!(!musl.iter().any(|l| l == "-lgcc_s" || l == "-lutil"));
        assert!(!musl.iter().any(|l| l == "-lssl" || l == "-lcrypto"));
        assert!(musl.iter().any(|l| l == "-lc"));

        let musl_tls = native_libs("x86_64-unknown-linux-musl", true);
        assert!(musl_tls.iter().any(|l| l == "-lssl"));
        assert!(musl_tls.iter().any(|l| l == "-lcrypto"));

        let linux = native_libs("x86_64-unknown-linux-gnu", false);
        assert!(!linux.iter().any(|l| l == "-lssl" || l == "-lcrypto"));
        let linux_tls = native_libs("x86_64-unknown-linux-gnu", true);
        assert!(linux_tls.iter().any(|l| l == "-lssl"));
        assert!(linux_tls.iter().any(|l| l == "-lcrypto"));
    }
}
