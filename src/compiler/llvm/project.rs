//! Finds every module a project `require`s, so that the whole project
//! compiles into one LLVM module (see `emit_llvm_modules`).
//!
//! The VM resolves `require` while the program runs; a native executable
//! has no compiler and no source files, so the modules are found at build
//! time instead. A call `require("name")` whose argument is a constant
//! string names a module the compiler can find, compile and include. The
//! resolution follows the VM's (`builtin_require`): the same order, the same
//! base directory (the entry script's), the same files.
//!
//! The standard library comes from two places: `math`, `string`, `table`,
//! `buffer` and `os` are part of the runtime (`libnyk_rt`), so requiring them
//! needs nothing here, and the bundled modules written in Neyuki on top of
//! runtime natives (`@neyuki/io`, `@neyuki/fs`, see [`BUNDLED_IN_NATIVE`])
//! are compiled in from their bundled source like any other module.
//!
//! A `require` whose argument is built while the program runs can only be
//! followed as far as its constant start: `require(\`scenes/{name}\`)`
//! includes every `.nyk` file of the project whose path starts with
//! `scenes/`, and each file module is registered under its path, so the
//! runtime resolves the name as the VM would (see `dynamic_files`).
//!
//! A native package's library (`[native]` in its `neyuki.toml`) for the
//! target being built is read here and embedded in the executable, which
//! writes it out and loads it the first time it is required (see
//! `crates/nyk_rt/src/extlib.rs`).
//!
//! A module that does not exist is a build error. What a native build cannot
//! include yet (the other standard library modules, `.nykb` bytecode) is a
//! warning, and the `require` fails when the program runs.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::ast::op::BinOp;
use crate::compiler::llvm::ModuleRoot;
use crate::compiler::mir::{
    LocalId, LocalKind, MirBody, MirProgram, MirSpreadSource, Operand, Place, Rvalue,
    StatementKind, TerminatorKind,
};
use crate::compiler::{self, OptLevel};
use crate::module_loader::{Located, ModuleLoader, packages};

/// The standard library modules that are part of `libnyk_rt` itself.
pub const RUNTIME_LIBRARIES: &[&str] = &[
    "math",
    "string",
    "table",
    "buffer",
    "os",
    "coroutine",
    "task",
    "bit",
    "bit32",
    "utf8",
    "json",
];

/// The bundled `lib/*.nyk` modules a native build compiles in: those whose
/// natives `libnyk_rt` has.
pub const BUNDLED_IN_NATIVE: &[&str] = &[
    "io", "fs", "net", "crypto", "http", "toml", "csv", "yaml", "ffi",
];

/// One module of a project, compiled.
pub struct ProjectModule {
    /// Its file, or for a bundled standard library module its name
    /// (`@neyuki/io`).
    pub path: PathBuf,
    /// Its file as error messages show it: relative to the entry script's
    /// directory, so that the executable does not reveal where it was built.
    pub shown: String,
    /// Whether it is a bundled standard library module.
    pub bundled: bool,
    pub program: MirProgram,
    /// The strings `require` names it by, each as a constant argument
    /// somewhere in the project.
    pub names: Vec<String>,
    /// Its file's paths relative to the entry script's directory and to the
    /// working directory, `/`-separated, for a `require` whose argument is
    /// not a constant (empty for bundled modules).
    pub paths: Vec<(String, ModuleRoot)>,
}

/// A native package's extension library, embedded in the executable.
pub struct NativeLibrary {
    /// The package (`@nyk/ui`).
    pub package: String,
    /// The library's file in the installed package.
    pub path: PathBuf,
    pub data: Vec<u8>,
    /// The strings `require` names it by (`@pkg/nyk/ui/native`).
    pub names: Vec<String>,
}

/// The entry script and every module it requires, directly or not. The
/// entry is first.
pub struct Project {
    pub modules: Vec<ProjectModule>,
    /// The native packages' libraries the project requires, for the target
    /// being built.
    pub natives: Vec<NativeLibrary>,
    /// Things the build could not check, such as a `require` with an
    /// argument that is not a constant string.
    pub warnings: Vec<String>,
}

/// The entry script of what a command line names: the file itself, or for
/// a directory the `entry` of its `neyuki.toml` (`main.nyk` without one),
/// as `neyuki build` finds it.
pub fn entry_of(input: &Path) -> Result<PathBuf, String> {
    if input.is_file() {
        return Ok(input.to_path_buf());
    }
    if !input.is_dir() {
        return Err(format!("{} does not exist", input.display()));
    }
    let manifest_path = input.join("neyuki.toml");
    let entry = if manifest_path.is_file() {
        let text = std::fs::read_to_string(&manifest_path)
            .map_err(|err| format!("cannot read {}: {}", manifest_path.display(), err))?;
        crate::pkg::PackageManifest::parse(&text)
            .map_err(|err| format!("{}: {}", manifest_path.display(), err))?
            .entry
    } else {
        "main.nyk".to_string()
    };
    let relative = crate::app::bundle::normalize(&entry).ok_or_else(|| {
        format!(
            "the entry script '{}' must be a path inside the project",
            entry
        )
    })?;
    let path = input.join(relative);
    if !path.is_file() {
        return Err(format!("entry script {} not found", path.display()));
    }
    Ok(path)
}

/// How a `require` call names its module.
#[derive(Debug, PartialEq, Eq)]
enum Required {
    Constant(String),
    /// Anything but a constant string: a string that starts with this
    /// constant (`"scenes/" .. name`, `\`scenes/{name}\``), or that is not
    /// known at all.
    Dynamic(Option<String>),
}

/// The locals of `body` that hold the global `require`, the constant
/// strings and the strings that start with a constant, each assigned once,
/// to read the arguments of its calls.
struct Locals {
    require: HashSet<LocalId>,
    strings: HashMap<LocalId, String>,
    prefixes: HashMap<LocalId, String>,
}

impl Locals {
    fn of(body: &MirBody) -> Self {
        let mut assigned: HashMap<LocalId, usize> = HashMap::new();
        // Parameters already hold a caller-supplied value on entry.
        for decl in &body.locals {
            if matches!(decl.kind, LocalKind::Arg) {
                assigned.insert(decl.id, 1);
            }
        }
        let mut require = HashSet::new();
        let mut strings = HashMap::new();
        let mut copies: Vec<(LocalId, LocalId)> = Vec::new();
        // `dst = lhs .. rhs`: `dst` starts with whatever `lhs` is or starts with.
        let mut concats: Vec<(LocalId, Operand)> = Vec::new();
        let mut note = |local: LocalId| *assigned.entry(local).or_insert(0) += 1;
        for bb in &body.blocks {
            for stmt in &bb.statements {
                match &stmt.kind {
                    StatementKind::Assign(place, rvalue) if place.projections.is_empty() => {
                        note(place.local);
                        match rvalue {
                            Rvalue::Global(name) if name == "require" => {
                                require.insert(place.local);
                            }
                            Rvalue::Use(Operand::Constant(
                                crate::compiler::mir::MirConst::String(s),
                            )) => {
                                strings.insert(place.local, s.clone());
                            }
                            Rvalue::Use(op) => {
                                if let Some(src) = Self::local(op) {
                                    copies.push((place.local, src));
                                }
                            }
                            Rvalue::BinaryOp {
                                op: BinOp::Concat,
                                lhs,
                                ..
                            } => concats.push((place.local, lhs.clone())),
                            _ => {}
                        }
                    }
                    StatementKind::VarargMany(locals) => locals.iter().for_each(|l| note(*l)),
                    _ => {}
                }
            }
            match &bb.terminator {
                TerminatorKind::Call { dsts, .. } | TerminatorKind::SpreadCall { dsts, .. } => {
                    dsts.iter().for_each(|l| note(*l));
                }
                TerminatorKind::ForPrep {
                    base,
                    limit,
                    step,
                    loop_var,
                    ..
                } => [base, limit, step, loop_var].iter().for_each(|l| note(**l)),
                TerminatorKind::ForLoop { base, .. } => note(*base),
                TerminatorKind::TForStep { vars, .. } => vars.iter().for_each(|l| note(*l)),
                _ => {}
            }
        }
        // A local assigned more than once may hold anything at the call.
        require.retain(|l| assigned.get(l) == Some(&1));
        strings.retain(|l, _| assigned.get(l) == Some(&1));
        copies.retain(|(dst, src)| assigned.get(dst) == Some(&1) && assigned.get(src) == Some(&1));
        concats.retain(|(dst, _)| assigned.get(dst) == Some(&1));
        let mut prefixes: HashMap<LocalId, String> = HashMap::new();
        loop {
            let mut changed = false;
            for &(dst, src) in &copies {
                if require.contains(&src) && require.insert(dst) {
                    changed = true;
                }
                if !strings.contains_key(&dst)
                    && let Some(val) = strings.get(&src).cloned()
                {
                    strings.insert(dst, val);
                    changed = true;
                }
                if !prefixes.contains_key(&dst)
                    && let Some(val) = prefixes.get(&src).cloned()
                {
                    prefixes.insert(dst, val);
                    changed = true;
                }
            }
            for (dst, lhs) in &concats {
                if prefixes.contains_key(dst) || strings.contains_key(dst) {
                    continue;
                }
                let start = match lhs {
                    Operand::Constant(crate::compiler::mir::MirConst::String(s)) => Some(s.clone()),
                    op => Self::local(op).and_then(|l| {
                        // Only a local assigned once is in either map.
                        strings.get(&l).or_else(|| prefixes.get(&l)).cloned()
                    }),
                };
                if let Some(start) = start {
                    prefixes.insert(*dst, start);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        Locals {
            require,
            strings,
            prefixes,
        }
    }

    fn local(op: &Operand) -> Option<LocalId> {
        match op {
            Operand::Copy(Place { local, projections })
            | Operand::Move(Place { local, projections })
                if projections.is_empty() =>
            {
                Some(*local)
            }
            _ => None,
        }
    }

    /// The module `callee(args...)` requires, when `callee` is `require`.
    fn required(&self, callee: &Operand, args: &[Operand], has_trailing: bool) -> Option<Required> {
        if !Self::local(callee).is_some_and(|l| self.require.contains(&l)) {
            return None;
        }
        Some(match args.first() {
            Some(Operand::Constant(crate::compiler::mir::MirConst::String(s))) => {
                Required::Constant(s.clone())
            }
            Some(arg) => match Self::local(arg) {
                Some(l) => match (self.strings.get(&l), self.prefixes.get(&l)) {
                    (Some(s), _) => Required::Constant(s.clone()),
                    (None, Some(start)) => Required::Dynamic(Some(start.clone())),
                    (None, None) => Required::Dynamic(None),
                },
                None => Required::Dynamic(None),
            },
            // `require(get_name())` or `require(...)` receives its argument from the spread.
            None if has_trailing => Required::Dynamic(None),
            // `require()` fails when it runs, whatever it names.
            None => return None,
        })
    }

    fn spread(&self, source: &MirSpreadSource, out: &mut Vec<Required>) {
        if let MirSpreadSource::Call {
            callee,
            args,
            trailing,
        } = source
        {
            out.extend(self.required(callee, args, trailing.is_some()));
            if let Some(trailing) = trailing {
                self.spread(trailing, out);
            }
        }
    }
}

/// Every `require` call in `body` and the functions inside it.
fn scan_requires(body: &MirBody, out: &mut Vec<Required>) {
    let locals = Locals::of(body);
    for bb in &body.blocks {
        for stmt in &bb.statements {
            match &stmt.kind {
                StatementKind::Defer { values, trailing } => {
                    if let Some((callee, args)) = values.split_first() {
                        out.extend(locals.required(callee, args, trailing.is_some()));
                    }
                    if let Some(trailing) = trailing {
                        locals.spread(trailing, out);
                    }
                }
                StatementKind::HoldReturn { source, .. } => locals.spread(source, out),
                _ => {}
            }
        }
        match &bb.terminator {
            TerminatorKind::Call { callee, args, .. } => {
                out.extend(locals.required(callee, args, false));
            }
            TerminatorKind::SpreadCall {
                callee,
                fixed_args,
                trailing,
                ..
            } => {
                out.extend(locals.required(callee, fixed_args, true));
                locals.spread(trailing, out);
            }
            TerminatorKind::SpreadList { source, .. }
            | TerminatorKind::SpreadReturn { source, .. } => locals.spread(source, out),
            _ => {}
        }
    }
    for child in &body.functions {
        scan_requires(child, out);
    }
}

/// The names of the standard library modules (`json`, `@neyuki/json`, ...):
/// the libraries every VM starts with, and the bundled `lib/*.nyk` ones.
fn stdlib_names() -> HashSet<String> {
    let mut names: HashSet<String> = crate::vm::machine::VM::new()
        .modules
        .keys()
        .cloned()
        .collect();
    names.extend(
        crate::vm::libs::BUNDLED_LIBRARIES
            .iter()
            .filter_map(|(name, _)| name.strip_prefix("@neyuki/"))
            .map(str::to_string),
    );
    names
}

/// What `require(spec)` finds.
enum Resolved {
    File(PathBuf),
    /// A bundled standard library module, by its `@neyuki/` name, with its
    /// source.
    Bundled(&'static str, &'static str),
    /// A library of the runtime: nothing to compile.
    Runtime,
    /// A native package's library for the target being built.
    Native {
        package: String,
        library: PathBuf,
    },
    /// Something that exists, which a native build cannot include (yet),
    /// and why.
    Unsupported(String),
}

/// Finds the file `require(spec)` loads, the way the VM does.
///
/// `native_target` is the `[native]` target of the build, `None` when no
/// package ships libraries for it.
fn resolve(
    spec: &str,
    base_dir: &Path,
    stdlib: &HashSet<String>,
    native_target: Option<&str>,
) -> Result<Resolved, String> {
    let bare = spec.strip_prefix("@neyuki/").unwrap_or(spec);
    if RUNTIME_LIBRARIES.contains(&bare) {
        return Ok(Resolved::Runtime);
    }
    if BUNDLED_IN_NATIVE.contains(&bare)
        && let Some((name, source)) = crate::vm::libs::BUNDLED_LIBRARIES
            .iter()
            .find(|(name, _)| name.strip_prefix("@neyuki/") == Some(bare))
    {
        return Ok(Resolved::Bundled(name, source));
    }
    if stdlib.contains(bare) {
        return Ok(Resolved::Unsupported(format!(
            "require(\"{}\"): this standard library module is not available in native builds yet \
             (math, string, table, buffer, os, coroutine, task, bit, utf8, json, @neyuki/io, \
             @neyuki/fs, @neyuki/net, @neyuki/crypto, @neyuki/http, @neyuki/toml, @neyuki/csv, \
             @neyuki/yaml and @neyuki/ffi are)",
            spec
        )));
    }
    if let Some(moved) = crate::vm::libs::moved_library_error(spec) {
        return Err(moved);
    }
    let path = Path::new(spec);
    if spec.contains('\0')
        || spec.contains("..")
        || spec.starts_with(['/', '\\'])
        || path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
    {
        return Err(format!(
            "security error: path traversal forbidden in require: '{}'",
            spec
        ));
    }
    let located = match packages::parse(spec) {
        Some(request) => {
            let host = crate::pkg::native::current_target();
            packages::locate_for_target(&request?, Some(base_dir), native_target.unwrap_or(&host))?
        }
        None => ModuleLoader::new()
            .with_base_dir(base_dir)
            .locate_module(spec)
            .map_err(|_| format!("cannot find module '{}'", spec))?,
    };
    match located {
        Located::Disk(file) if file.extension().is_some_and(|ext| ext == "nykb") => {
            Ok(Resolved::Unsupported(format!(
                "require(\"{}\"): precompiled bytecode (.nykb) is not supported in native builds",
                spec
            )))
        }
        Located::Disk(file) => Ok(Resolved::File(file)),
        Located::Native { package, file } => match (*file, native_target) {
            (Located::Disk(library), Some(_)) => Ok(Resolved::Native { package, library }),
            _ => Ok(Resolved::Unsupported(format!(
                "require(\"{}\"): {} is a native package, and native packages have no \
                 libraries for this target",
                spec, package
            ))),
        },
        Located::Bundled(_) => Err(format!("cannot find module '{}'", spec)),
    }
}

fn compile_file(path: &Path, opt_level: OptLevel) -> Result<MirProgram, String> {
    let source = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {}", path.display(), err))?;
    compile_text(&source, &path.to_string_lossy(), opt_level)
}

fn compile_text(source: &str, name: &str, opt_level: OptLevel) -> Result<MirProgram, String> {
    compiler::compile_source_to_mir(
        source,
        name,
        compiler::Options::RUN.with_opt_level(opt_level),
    )
}

/// A spelling of a module path the way the runtime compares them:
/// `/`-separated, without empty or `.` parts (`./src//x.nyk` is
/// `src/x.nyk`), keeping a trailing `/`, which says "inside this directory"
/// for a prefix.
fn normalize_path(path: &str) -> String {
    let mut out = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/");
    if path.ends_with(['/', '\\']) && !out.is_empty() {
        out.push('/');
    }
    out
}

/// `file` relative to `root`, normalized, when it is inside it. Both are
/// canonicalized first, so `./src/../src/x.nyk` and symlinked roots agree.
fn relative_path(file: &Path, root: &Path) -> Option<String> {
    let file = std::fs::canonicalize(file).ok()?;
    let root = std::fs::canonicalize(root).ok()?;
    let rel = file.strip_prefix(&root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    Some(parts.join("/"))
}

/// How error messages name the module `file` of a project in `base_dir`: its
/// path in the project, else in the working directory, else its name.
fn shown_path(file: &Path, base_dir: &Path) -> String {
    module_roots(base_dir)
        .iter()
        .find_map(|(root, _)| relative_path(file, root))
        .or_else(|| Some(file.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| file.display().to_string())
}

/// The roots a module path is relative to, in the order the VM searches
/// them: the entry script's directory, then the working directory.
fn module_roots(base_dir: &Path) -> [(PathBuf, ModuleRoot); 2] {
    [
        (base_dir.to_path_buf(), ModuleRoot::Entry),
        (PathBuf::from("."), ModuleRoot::WorkingDir),
    ]
}

/// Calls `found` with every file under `dir`, skipping hidden entries,
/// installed packages, symlinked directories (which could loop) and the
/// directories `descend` turns down.
fn walk(dir: &Path, descend: &impl Fn(&Path) -> bool, found: &mut impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == crate::pkg::paths::PACKAGES_DIR {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if descend(&entry.path()) {
                walk(&entry.path(), descend, found);
            }
        } else if kind.is_file() || kind.is_symlink() {
            found(&entry.path());
        }
    }
}

/// The source files a `require` of a string starting with `prefix` may
/// load: every `.nyk` file of the project whose path, relative to the entry
/// script's directory or to the working directory, starts with `prefix` or
/// its dotted spelling (`scenes.` for `scenes/`). `None` when the prefix
/// says nothing about the files (empty, a package, a path outside the
/// project).
fn dynamic_files(prefix: &str, base_dir: &Path) -> Option<Vec<PathBuf>> {
    let mut starts = vec![normalize_path(prefix)];
    let dotted = normalize_path(&prefix.replace('.', "/"));
    if !starts.contains(&dotted) {
        starts.push(dotted);
    }
    if starts[0].is_empty()
        || prefix.starts_with(['@', '/', '\\'])
        || prefix.contains("..")
        || Path::new(prefix).is_absolute()
    {
        return None;
    }
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for (root, _) in module_roots(base_dir) {
        for start in &starts {
            let dir = match start.rfind('/') {
                Some(slash) => root.join(&start[..slash]),
                None => root.clone(),
            };
            // Only into directories that can hold a match: `scenes/` for
            // `scenes/a`, everything below `scenes/` for `scenes/`.
            let descend = |sub: &Path| {
                relative_path(sub, &root).is_some_and(|rel| {
                    let rel = format!("{}/", rel);
                    start.starts_with(&rel) || rel.starts_with(start.as_str())
                })
            };
            walk(&dir, &descend, &mut |file| {
                let is_source = file.extension().is_some_and(|ext| ext == "nyk");
                if is_source
                    && relative_path(file, &root).is_some_and(|rel| rel.starts_with(start.as_str()))
                    && seen.insert(std::fs::canonicalize(file).unwrap_or_else(|_| file.into()))
                {
                    files.push(file.to_path_buf());
                }
            });
        }
    }
    Some(files)
}

/// Compiles the entry script and every module reachable from it through
/// `require` with a constant string, or with a string that starts with one
/// (see [`dynamic_files`]).
///
/// Like the VM, every module is found from the entry script's directory,
/// whichever file requires it, and one file is one module however it is
/// spelled (`util/x`, `./util/x.nyk`, `util.x`).
///
/// `native_target` is the `[native]` target (`x86_64-linux`) whose libraries
/// native packages contribute (see `crate::pkg::native::target_of_triple`).
pub fn load(
    entry: &Path,
    opt_level: OptLevel,
    native_target: Option<&str>,
) -> Result<Project, String> {
    let base_dir = match entry.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut modules = vec![ProjectModule {
        shown: shown_path(entry, &base_dir),
        path: entry.to_path_buf(),
        bundled: false,
        program: compile_file(entry, opt_level)?,
        names: Vec::new(),
        paths: Vec::new(),
    }];
    // The entry is not a module `require` can name: requiring its file loads
    // a second copy, as it does in the VM.
    let mut ids: HashMap<PathBuf, usize> = HashMap::new();
    let mut natives: Vec<NativeLibrary> = Vec::new();
    let stdlib = stdlib_names();
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let warn = |warnings: &mut Vec<String>, message: String| {
        if !warnings.contains(&message) {
            warnings.push(message);
        }
    };
    let mut next = 0;
    while next < modules.len() {
        let mut found = Vec::new();
        scan_requires(&modules[next].program.main, &mut found);
        let from = modules[next].path.display().to_string();
        let mut unknown = false;
        for required in found {
            let spec = match required {
                Required::Constant(spec) => spec,
                Required::Dynamic(prefix) => {
                    let files = prefix
                        .as_deref()
                        .and_then(|prefix| Some((prefix, dynamic_files(prefix, &base_dir)?)));
                    let Some((prefix, files)) = files else {
                        unknown = true;
                        continue;
                    };
                    if files.is_empty() {
                        warn(
                            &mut warnings,
                            format!(
                                "{}: require(\"{}\" .. ...) matches no .nyk file of the project; \
                                 it fails when the program runs",
                                from, prefix
                            ),
                        );
                    }
                    for file in files {
                        let key = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
                        if ids.contains_key(&key) {
                            continue;
                        }
                        // Any file under the prefix is included, and one that does
                        // not compile may well never be required: the require of
                        // it fails instead of the build.
                        match compile_file(&file, opt_level) {
                            Ok(program) => {
                                modules.push(ProjectModule {
                                    shown: shown_path(&file, &base_dir),
                                    path: file,
                                    bundled: false,
                                    program,
                                    names: Vec::new(),
                                    paths: Vec::new(),
                                });
                                ids.insert(key, modules.len() - 1);
                            }
                            Err(err) => warn(
                                &mut warnings,
                                format!(
                                    "{}: require(\"{}\" .. ...) may load {}, which does not \
                                     compile, so requiring it fails when the program runs:\n{}",
                                    from,
                                    prefix,
                                    file.display(),
                                    err
                                ),
                            ),
                        }
                    }
                    continue;
                }
            };
            let (file, bundled_source) = match resolve(&spec, &base_dir, &stdlib, native_target) {
                Ok(Resolved::File(file)) => (file, None),
                Ok(Resolved::Bundled(name, source)) => (PathBuf::from(name), Some(source)),
                Ok(Resolved::Runtime) => continue,
                Ok(Resolved::Native { package, library }) => {
                    let found = natives.iter().position(|n| n.path == library);
                    let index = match found {
                        Some(index) => index,
                        None => match std::fs::read(&library) {
                            Ok(data) => {
                                natives.push(NativeLibrary {
                                    package,
                                    path: library,
                                    data,
                                    names: Vec::new(),
                                });
                                natives.len() - 1
                            }
                            Err(err) => {
                                errors.push(format!(
                                    "{}: cannot read {}'s native library {}: {}",
                                    from,
                                    package,
                                    library.display(),
                                    err
                                ));
                                continue;
                            }
                        },
                    };
                    if !natives[index].names.contains(&spec) {
                        natives[index].names.push(spec);
                    }
                    continue;
                }
                Ok(Resolved::Unsupported(why)) => {
                    warn(
                        &mut warnings,
                        format!("{}: {}; it fails when the program runs", from, why),
                    );
                    continue;
                }
                Err(err) => {
                    let message = format!("{}: {}", from, err);
                    if !errors.contains(&message) {
                        errors.push(message);
                    }
                    continue;
                }
            };
            let key = match bundled_source {
                Some(_) => file.clone(),
                None => std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone()),
            };
            let compiled = || match bundled_source {
                Some(source) => compile_text(source, &file.to_string_lossy(), opt_level),
                None => compile_file(&file, opt_level),
            };
            let id = match ids.get(&key) {
                Some(&id) => id,
                None => match compiled() {
                    Ok(program) => {
                        modules.push(ProjectModule {
                            bundled: bundled_source.is_some(),
                            shown: match bundled_source {
                                Some(_) => file.to_string_lossy().into_owned(),
                                None => shown_path(&file, &base_dir),
                            },
                            path: file,
                            program,
                            names: Vec::new(),
                            paths: Vec::new(),
                        });
                        ids.insert(key, modules.len() - 1);
                        modules.len() - 1
                    }
                    Err(err) => {
                        // Say which file asked for it, as the VM's error does
                        // for the module that fails.
                        errors.push(format!("{}: in module '{}': {}", from, spec, err));
                        continue;
                    }
                },
            };
            if !modules[id].names.contains(&spec) {
                modules[id].names.push(spec);
            }
        }
        if unknown {
            warn(
                &mut warnings,
                format!(
                    "{}: require() with an argument that neither is nor starts with a constant \
                     string; it can only load a module that the project requires by name or \
                     by a constant start somewhere, and fails when the program runs otherwise",
                    from
                ),
            );
        }
        next += 1;
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    for module in modules.iter_mut().skip(1).filter(|m| !m.bundled) {
        for (root, kind) in module_roots(&base_dir) {
            if let Some(rel) = relative_path(&module.path, &root)
                && !module.paths.contains(&(rel.clone(), kind))
            {
                module.paths.push((rel, kind));
            }
        }
    }
    Ok(Project {
        modules,
        natives,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requires(source: &str) -> Vec<Required> {
        let program =
            compiler::compile_source_to_mir(source, "t", compiler::Options::RUN).expect("compiles");
        let mut found = Vec::new();
        scan_requires(&program.main, &mut found);
        found
    }

    #[test]
    fn test_scan_finds_constant_and_dynamic_requires_in_nested_functions() {
        let found = requires(
            "\
local a = require(\"a\")
local function f(name)
  local inner = function() return require(\"deep/b\") end
  return require(name), inner
end
local path = \"x\"
path = path .. \"y\"
print(a, f, require(path))",
        );
        let constants: Vec<&str> = found
            .iter()
            .filter_map(|r| match r {
                Required::Constant(s) => Some(s.as_str()),
                Required::Dynamic(_) => None,
            })
            .collect();
        // The optimizer folds `path .. "y"` to the constant "xy".
        assert_eq!(constants, ["a", "xy", "deep/b"]);
        assert_eq!(
            found
                .iter()
                .filter(|r| **r == Required::Dynamic(None))
                .count(),
            1
        );
    }

    #[test]
    fn test_a_local_named_require_is_not_the_builtin() {
        assert!(
            requires("local function require(x) return x end\nprint(require(\"a\"))").is_empty()
        );
    }

    #[test]
    fn test_scan_detects_spread_call_and_local_copies() {
        let found = requires(
            "\
local function pick() return \"dyn\" end
local req = require
local p = \"copied\"
local q = p
local a = req(q)
local b = require(pick())
print(a, b)",
        );
        assert!(found.contains(&Required::Constant("copied".to_string())));
        assert!(found.contains(&Required::Dynamic(None)));
    }

    #[test]
    fn test_scan_keeps_the_constant_start_of_concatenations_and_templates() {
        let found = requires(
            "\
local function load(name, kind)
  local a = require(`scenes/{name}`)
  local base = \"lib/\" .. kind
  local b = require(base .. \"/\" .. name)
  local c = require(name .. \".nyk\")
  return a, b, c
end
print(load)",
        );
        assert!(found.contains(&Required::Dynamic(Some("scenes/".to_string()))));
        assert!(found.contains(&Required::Dynamic(Some("lib/".to_string()))));
        assert!(found.contains(&Required::Dynamic(None)));
    }

    #[test]
    fn test_paths_are_normalized_like_the_runtime_compares_them() {
        assert_eq!(normalize_path("./src//scenes/"), "src/scenes/");
        assert_eq!(normalize_path("src\\x.nyk"), "src/x.nyk");
        assert_eq!(normalize_path("./"), "");
    }

    #[test]
    fn test_dynamic_files_follow_the_constant_start() {
        let dir = std::env::temp_dir().join(format!("neyuki-dynamic-{}", std::process::id()));
        for file in [
            "scenes/a.nyk",
            "scenes/deep/b.nyk",
            "scenes/notes.txt",
            "scenes_old/c.nyk",
            "scenes/.hidden/d.nyk",
            "neyuki_packages/x/scenes/e.nyk",
        ] {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "return 1").unwrap();
        }
        let rel = |files: Vec<PathBuf>| -> Vec<String> {
            files
                .iter()
                .map(|f| relative_path(f, &dir).unwrap())
                .collect()
        };
        assert_eq!(
            rel(dynamic_files("scenes/", &dir).unwrap()),
            ["scenes/a.nyk", "scenes/deep/b.nyk"]
        );
        assert_eq!(
            rel(dynamic_files("./scenes.", &dir).unwrap()),
            ["scenes/a.nyk", "scenes/deep/b.nyk"]
        );
        assert_eq!(
            rel(dynamic_files("scenes", &dir).unwrap()),
            ["scenes/a.nyk", "scenes/deep/b.nyk", "scenes_old/c.nyk"]
        );
        assert!(dynamic_files("", &dir).is_none());
        assert!(dynamic_files("@pkg/janis/", &dir).is_none());
        assert!(dynamic_files("../", &dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_entry_of_reads_the_manifest() {
        let dir = std::env::temp_dir().join(format!("neyuki-entry-of-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(entry_of(&dir).unwrap_err().contains("main.nyk"));
        std::fs::write(dir.join("start.nyk"), "").unwrap();
        std::fs::write(
            dir.join("neyuki.toml"),
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\nentry = \"start.nyk\"\n",
        )
        .unwrap();
        assert_eq!(entry_of(&dir).unwrap(), dir.join("start.nyk"));
        assert_eq!(
            entry_of(&dir.join("start.nyk")).unwrap(),
            dir.join("start.nyk")
        );
        assert!(
            entry_of(&dir.join("gone"))
                .unwrap_err()
                .contains("does not exist")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
