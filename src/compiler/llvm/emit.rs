//! LLVM IR module assembly and C `main` entrypoint generation.

use crate::compiler::OptLevel;
use crate::compiler::llvm::codegen::{
    FunctionEmitter, LlvmModuleCollector, emit_bigint_caches, emit_field_sites,
    emit_string_constants, emit_user_globals, main_symbol,
};
use crate::compiler::llvm::debug::DebugInfo;
use crate::compiler::llvm::runtime::{ABI_SYMBOL, RuntimeMode, emit_runtime_prelude};
use crate::compiler::llvm::target::TargetSpec;
use crate::compiler::mir::MirProgram;

/// How a module is emitted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LlvmOptions {
    pub runtime: RuntimeMode,
    /// The `target triple` / `target datalayout` header; none when `None`.
    pub target: Option<TargetSpec>,
    /// Whether to emit line tables, for the location and stack trace of an
    /// error (see `debug.rs`).
    pub debug: bool,
}

/// Emits standalone textual LLVM IR (`.ll`) for a compiled [`MirProgram`],
/// with the built-in runtime and no target header.
pub fn emit_llvm_ir(program: &MirProgram, opt_level: OptLevel) -> String {
    emit_llvm_ir_with(program, opt_level, &LlvmOptions::default())
}

/// Emits textual LLVM IR (`.ll`) for a compiled [`MirProgram`].
pub fn emit_llvm_ir_with(
    program: &MirProgram,
    opt_level: OptLevel,
    options: &LlvmOptions,
) -> String {
    let entry = ModuleUnit {
        program,
        file: "",
        names: &[],
        paths: &[],
    };
    emit_llvm_modules(&[entry], opt_level, options)
}

/// One module of a program that is emitted as a single LLVM module.
pub struct ModuleUnit<'a> {
    pub program: &'a MirProgram,
    /// Its file as error messages show it.
    pub file: &'a str,
    /// The strings `require` names this module by. The entry script has
    /// none: nothing requires it.
    pub names: &'a [String],
    /// Where its file is, for a `require` whose argument is built while the
    /// program runs: `/`-separated paths relative to a [`ModuleRoot`].
    pub paths: &'a [(String, ModuleRoot)],
}

/// What a module's registered path is relative to, in the order the VM
/// searches them (`ModuleLoader::resolve_module`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleRoot {
    /// The entry script's directory.
    Entry = 0,
    /// The working directory of the build.
    WorkingDir = 1,
}

/// A file embedded in the executable, which the program reads with
/// `fs.read`, `fs.readBuffer` and the rest of `@neyuki/fs` (see
/// `crates/nyk_rt/src/fslib.rs`).
pub struct Asset {
    /// Its path inside the project, normalized (`assets/boom.wav`).
    pub path: String,
    pub data: Vec<u8>,
}

/// A native package's extension library, embedded in the executable,
/// which writes it to a cache directory and loads it the first time one of
/// its `names` is required (see `crates/nyk_rt/src/extlib.rs`).
pub struct NativeUnit<'a> {
    /// The strings `require` names it by (`@pkg/nyk/ui/native`).
    pub names: &'a [String],
    /// The package, for error messages (`@nyk/ui`).
    pub package: &'a str,
    /// The library's file name (`libnyk_ui.so`), which it is written out as.
    pub file_name: &'a str,
    pub data: &'a [u8],
}

/// Emits textual LLVM IR (`.ll`) for a program of several modules: the
/// first of `units` is the entry script, which `main` runs, and the others
/// are the modules it (transitively) `require`s. They share one LLVM module,
/// with a symbol prefix per module, and `main` registers each of them with
/// the runtime under its `names` (see `__nyk_module`) and its `paths` (see
/// `__nyk_module_path`) for `require`.
pub fn emit_llvm_modules(
    units: &[ModuleUnit],
    opt_level: OptLevel,
    options: &LlvmOptions,
) -> String {
    emit_llvm_program(units, &[], &[], opt_level, options)
}

/// Which optional TLS-backed bundled modules (`@neyuki/net`, `@neyuki/http`)
/// a set of compiled module units includes. Both IR emission (which calls
/// `__nyk_init_net` / `__nyk_init_http`) and native linking (which adds
/// platform TLS libraries) share this check so they cannot drift apart.
pub(crate) fn tls_modules(units: &[ModuleUnit]) -> (bool, bool) {
    let mut net = false;
    let mut http = false;
    for unit in units.iter().skip(1) {
        for name in unit.names {
            match name.strip_prefix("@neyuki/").unwrap_or(name.as_str()) {
                "net" => net = true,
                "http" => http = true,
                _ => {}
            }
        }
    }
    (net, http)
}

/// Like [`emit_llvm_modules`], with `assets` and the libraries of native
/// packages (`natives`) embedded in the module: each is a constant that
/// `main` registers with the runtime (`__nyk_asset`, `__nyk_native_module`)
/// before the entry script runs.
pub fn emit_llvm_program(
    units: &[ModuleUnit],
    assets: &[Asset],
    natives: &[NativeUnit],
    opt_level: OptLevel,
    options: &LlvmOptions,
) -> String {
    let mut collector = LlvmModuleCollector::new();
    if options.debug {
        let files: Vec<&str> = units.iter().map(|unit| unit.file).collect();
        collector.debug = Some(DebugInfo::new(&files));
    }
    for (module, unit) in units.iter().enumerate() {
        collector.collect_program(unit.program, module);
    }

    let mut fn_ir = String::new();
    for (module, unit) in units.iter().enumerate() {
        let emitter = FunctionEmitter::new(&mut collector, module, 0, options.runtime);
        fn_ir.push_str(&emitter.emit_body(&unit.program.main, &main_symbol(module)));
    }

    let mut registrations = String::new();
    let (init_net, init_http) = tls_modules(units);
    for (module, unit) in units.iter().enumerate().skip(1) {
        for name in unit.names {
            let sym = collector.intern_name(name);
            registrations.push_str(&format!(
                "  call void @__nyk_module(ptr {}, ptr @{}.closure)\n",
                sym,
                main_symbol(module)
            ));
        }
        for (path, root) in unit.paths {
            let sym = collector.intern_name(path);
            registrations.push_str(&format!(
                "  call void @__nyk_module_path(ptr {}, i32 {}, ptr @{}.closure)\n",
                sym,
                *root as u32,
                main_symbol(module)
            ));
        }
    }
    if init_net {
        registrations.push_str("  call void @__nyk_init_net()\n");
    }
    if init_http {
        registrations.push_str("  call void @__nyk_init_http()\n");
    }

    let mut asset_data = String::new();
    for (i, asset) in assets.iter().enumerate() {
        let name = collector.intern_name(&asset.path);
        asset_data.push_str(&format!(
            "@.asset.{} = private unnamed_addr constant [{} x i8] {}, align 16\n",
            i,
            asset.data.len(),
            llvm_bytes(&asset.data)
        ));
        registrations.push_str(&format!(
            "  call void @__nyk_asset(ptr {}, ptr @.asset.{}, i64 {})\n",
            name,
            i,
            asset.data.len()
        ));
    }
    for (i, native) in natives.iter().enumerate() {
        asset_data.push_str(&format!(
            "@.native.{} = private unnamed_addr constant [{} x i8] {}, align 16\n",
            i,
            native.data.len(),
            llvm_bytes(native.data)
        ));
        let package = collector.intern_name(native.package);
        let file_name = collector.intern_name(native.file_name);
        for name in native.names {
            let sym = collector.intern_name(name);
            registrations.push_str(&format!(
                "  call void @__nyk_native_module(ptr {}, ptr {}, ptr {}, ptr @.native.{}, i64 {})\n",
                sym,
                package,
                file_name,
                i,
                native.data.len()
            ));
        }
    }
    if !asset_data.is_empty() {
        asset_data.push('\n');
    }

    let opt_note = match opt_level {
        OptLevel::O0 => "-O0",
        OptLevel::O1 => "-O1",
    };
    let runtime_note = match options.runtime {
        RuntimeMode::Builtin => "built-in runtime",
        RuntimeMode::Extern => "external runtime",
    };

    let mut out = format!(
        "; Generated by neyuki compiler LLVM backend ({}, {})\n",
        opt_note, runtime_note
    );
    if let Some(target) = &options.target {
        out.push_str(&target.header());
    }
    out.push('\n');
    emit_runtime_prelude(&mut out, options.runtime);
    out.push_str(&emit_string_constants(&collector.string_literals));
    out.push_str(&emit_bigint_caches(&collector.bigint_caches));
    out.push_str(&emit_field_sites(&collector.field_sites));
    out.push_str(&asset_data);
    if options.runtime == RuntimeMode::Builtin {
        out.push_str(&emit_user_globals(&collector.user_globals));
    }
    out.push_str(&fn_ir);
    // The collector scans the stack from `%stack_base` down, so the frame of
    // `nyk_main` must not become part of this one.
    out.push_str(&format!(
        "\ndefine i32 @main() {{\nentry:\n  %stack_base = alloca i64\n  call void @{}()\n  call void @__nyk_gc_init(ptr %stack_base)\n{}  %res = call i32 @nyk_main(ptr @nyk_main.closure, ptr null, i32 0) noinline\n  call void @__nyk_finish()\n  ret i32 0\n}}\n",
        ABI_SYMBOL, registrations
    ));
    if let Some(debug) = &collector.debug {
        out.push_str(&debug.finish());
    }
    out
}

/// `data` as an LLVM IR array initializer: a `c"..."` literal with
/// printable ASCII kept as it is and every other byte escaped, or
/// `zeroinitializer` when empty.
fn llvm_bytes(data: &[u8]) -> String {
    if data.is_empty() {
        return "zeroinitializer".to_string();
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(data.len() * 2 + 3);
    out.push_str("c\"");
    for &b in data {
        if (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\' {
            out.push(b as char);
        } else {
            out.push('\\');
            out.push(HEX[usize::from(b >> 4)] as char);
            out.push(HEX[usize::from(b & 15)] as char);
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_llvm_bytes_escapes_everything_but_printable_ascii() {
        assert_eq!(llvm_bytes(b""), "zeroinitializer");
        assert_eq!(
            llvm_bytes(b"RIFF\0\xff\"\\ok\n"),
            "c\"RIFF\\00\\FF\\22\\5Cok\\0A\""
        );
    }
}
