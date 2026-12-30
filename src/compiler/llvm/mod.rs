//! Textual LLVM IR backend lowering from [`MirProgram`].

pub mod codegen;
pub mod debug;
pub mod emit;
pub mod native;
pub mod project;
pub mod rtlib;
pub mod runtime;
pub mod summary;
pub mod target;
pub mod types;

pub use emit::{
    Asset, LlvmOptions, ModuleRoot, ModuleUnit, NativeUnit, emit_llvm_ir, emit_llvm_ir_with,
    emit_llvm_modules, emit_llvm_program,
};
pub use runtime::RuntimeMode;
pub use target::TargetSpec;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::hir::lower_ast;
    use crate::compiler::mir::{lower_thir_to_mir, optimize_mir};
    use crate::compiler::thir::lower_hir_to_thir;
    use crate::compiler::{OptLevel, compile_source, compile_source_to_llvm_ir};

    #[test]
    fn test_emit_llvm_ir_contains_entry_runtime_and_functions() {
        let code = "\
local function fib(n: int): int
  if n <= 1 then
    return n
  end
  return fib(n - 1) + fib(n - 2)
end
print(fib(10))";
        let stmts = compile_source(code).expect("syntax error");
        let hir = lower_ast(&stmts, None, OptLevel::O1);
        let thir = lower_hir_to_thir(&hir);
        let mut mir = lower_thir_to_mir(&thir, false);
        optimize_mir(&mut mir, OptLevel::O1);

        let ll = emit_llvm_ir(&mir, OptLevel::O1);
        assert!(ll.contains("%NykVal = type { i8, i64 }"));
        assert!(ll.contains("define i32 @nyk_fn_0_0_fib(ptr %env, ptr %args, i32 %argc)"));
        assert!(ll.contains("define i32 @nyk_main(ptr %env, ptr %args, i32 %argc)"));
        assert!(ll.contains("define i32 @main()"));
        assert!(ll.contains("call void @__nyk_print_one("));
    }

    #[test]
    fn test_emit_llvm_ir_numeric_for_and_strings() {
        let code = "\
local sum = 0
for i = 1, 5 do
  sum = sum + i
end
print(\"sum\", sum)";
        let stmts = compile_source(code).expect("syntax error");
        let hir = lower_ast(&stmts, None, OptLevel::O1);
        let thir = lower_hir_to_thir(&hir);
        let mut mir = lower_thir_to_mir(&thir, false);
        optimize_mir(&mut mir, OptLevel::O1);

        let ll = emit_llvm_ir(&mir, OptLevel::O1);
        assert!(ll.contains("@.str.0 = private unnamed_addr constant <{ i64, [4 x i8] }> <{ i64 3, [4 x i8] c\"sum\\00\" }>, align 8"));
        assert!(ll.contains("call %NykVal @__nyk_add("));
        assert!(ll.contains("call %NykVal @__nyk_le("));
    }

    fn emit(code: &str) -> String {
        emit_with(code, &LlvmOptions::default())
    }

    fn emit_with(code: &str, options: &LlvmOptions) -> String {
        let stmts = compile_source(code).expect("syntax error");
        let hir = lower_ast(&stmts, None, OptLevel::O1);
        let thir = lower_hir_to_thir(&hir);
        let mut mir = lower_thir_to_mir(&thir, false);
        optimize_mir(&mut mir, OptLevel::O1);
        emit_llvm_ir_with(&mir, OptLevel::O1, options)
    }

    /// A program that calls every runtime function.
    const USES_THE_RUNTIME: &str = "\
local t = { 1, 2 }
t.x = #\"ab\" .. \"c\"
local y = t.x
for k, v in t do end
local v = Vector3.new(8, 1, 8)
local n = 0
local function bump() n = n + 1 return n end
local function va(...) return ... end
print(y, v, bump(), va(1))";

    /// `(name, return type, parameter types)` of every `declare` of a
    /// runtime function.
    fn runtime_declares(ll: &str) -> Vec<(String, String, String)> {
        ll.lines()
            .filter_map(|line| {
                let rest = line.strip_prefix("declare ")?;
                let (ret, rest) = rest.split_once(" @__nyk_")?;
                let (name, params) = rest.split_once('(')?;
                let params = params.split(')').next().unwrap_or("");
                Some((name.to_string(), ret.to_string(), params.to_string()))
            })
            .collect()
    }

    #[test]
    fn test_extern_runtime_only_declares_runtime_functions() {
        let options = LlvmOptions {
            runtime: RuntimeMode::Extern,
            target: None,
            debug: false,
        };
        let ll = emit_with(USES_THE_RUNTIME, &options);
        let declared: Vec<String> = runtime_declares(&ll)
            .into_iter()
            .map(|(n, _, _)| n)
            .collect();
        for name in [
            "error",
            "global_get",
            "global_set",
            "upval_get",
            "upval_set",
            "upval_cell",
            "cell_new",
            "import_get",
            "table_new",
            "table_get",
            "table_set",
            "field_get",
            "field_set",
            "table_append",
            "concat",
            "len",
            "str_same",
            "str_cmp",
            "closure",
            "call_dyn",
            "call_owned",
            "tfor_step",
            "ret_buf",
            "module",
            "module_path",
            "native_module",
            "init_net",
            "init_http",
            "print_val",
            "asset",
            "arith_mm",
            "compare_mm",
            "bigint",
            "finish",
            "gc_init",
            "abi_6",
        ] {
            assert!(declared.iter().any(|d| d == name), "{} not declared", name);
            assert!(
                !ll.lines()
                    .any(|l| l.starts_with("define") && l.contains(&format!(" @__nyk_{}(", name))),
                "{} is defined in extern mode",
                name
            );
        }
        assert_eq!(declared.len(), 40, "{:?}", declared);
        // The small helpers stay defined, so they still inline.
        for helper in ["mk_int", "truthy", "as_f64", "add", "idiv", "eq", "lt"] {
            assert!(
                ll.contains(&format!("@__nyk_{}(", helper)) && ll.contains("alwaysinline"),
                "{} missing",
                helper
            );
            assert!(
                ll.contains(&format!("define internal %NykVal @__nyk_{}(", helper))
                    || ll.contains(&format!("define internal i1 @__nyk_{}(", helper))
                    || ll.contains(&format!("define internal double @__nyk_{}(", helper))
            );
        }
    }

    /// An incompatible `libnyk_rt` must fail to link, which only works if
    /// the ABI version is raised with the ABI.
    #[test]
    fn test_abi_version_covers_the_declarations() {
        use runtime::{ABI_SYMBOL, EXTERN_DECLS};
        let declare = format!("declare void @{}()\n", ABI_SYMBOL);
        assert!(EXTERN_DECLS.contains(&declare));
        let nyk_rt =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/nyk_rt/src/lib.rs");
        let nyk_rt = std::fs::read_to_string(nyk_rt).expect("read nyk_rt");
        assert!(nyk_rt.contains(&format!("fn {}()", ABI_SYMBOL)));
        assert_eq!(
            crate::pkg::sha256_hex(EXTERN_DECLS.as_bytes()),
            "7236a16137649203577bba59a0db1342d8609ba737848769fadd712eeeddfa56",
            "the runtime functions changed: raise the number in {} (runtime.rs, \
             nyk_rt's lib.rs and the tests here), then update this checksum",
            ABI_SYMBOL
        );
    }

    #[test]
    fn test_builtin_runtime_matches_the_extern_signatures() {
        let builtin = emit(USES_THE_RUNTIME);
        let extern_ll = emit_with(
            USES_THE_RUNTIME,
            &LlvmOptions {
                runtime: RuntimeMode::Extern,
                target: None,
                debug: false,
            },
        );
        for (name, ret, params) in runtime_declares(&extern_ll) {
            let def_start = format!("define internal {} @__nyk_{}(", ret, name);
            let line = builtin
                .lines()
                .find(|l| l.starts_with(&def_start))
                .unwrap_or_else(|| panic!("{} not defined in builtin mode", name));
            let def_params = line[def_start.len()..].split(')').next().unwrap_or("");
            // Drop the parameter names: `i8 zeroext %tag` -> `i8 zeroext`.
            let types: Vec<String> = def_params
                .split(", ")
                .filter(|p| !p.is_empty())
                .map(|p| {
                    p.split(' ')
                        .filter(|w| !w.starts_with('%'))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect();
            assert_eq!(types.join(", "), params, "signature of {} differs", name);
        }
    }

    #[test]
    fn test_runtime_calls_pass_no_aggregates() {
        // At the runtime boundary values are (i8, i64) pairs and results come
        // back through an out-pointer (see runtime.rs), never `%NykVal` by
        // value, which the Windows x64 C ABI passes differently.
        for mode in [RuntimeMode::Builtin, RuntimeMode::Extern] {
            let ll = emit_with(
                USES_THE_RUNTIME,
                &LlvmOptions {
                    runtime: mode,
                    target: None,
                    debug: false,
                },
            );
            for (name, _, _) in runtime_declares(&emit_with(
                USES_THE_RUNTIME,
                &LlvmOptions {
                    runtime: RuntimeMode::Extern,
                    target: None,
                    debug: false,
                },
            )) {
                let call = format!("@__nyk_{}(", name);
                for line in ll.lines().filter(|l| l.contains(&call)) {
                    assert!(!line.contains("%NykVal %"), "{:?}: {}", mode, line);
                    assert!(
                        line.trim_start().starts_with("call void")
                            || line.contains("= call ptr @__nyk_")
                            || line.contains("= call i32 @__nyk_")
                            || line.starts_with("define")
                            || line.starts_with("declare"),
                        "{:?}: {}",
                        mode,
                        line
                    );
                }
            }
        }
    }

    #[test]
    fn test_target_header() {
        let ll = emit_with(
            "print(1)",
            &LlvmOptions {
                runtime: RuntimeMode::Builtin,
                target: Some(TargetSpec {
                    triple: "x86_64-pc-windows-msvc".to_string(),
                    datalayout: Some("e-m:w-i64:64-n8:16:32:64-S128".to_string()),
                }),
                debug: false,
            },
        );
        let header: Vec<&str> = ll.lines().take(3).collect();
        assert_eq!(
            header[1..],
            [
                "target datalayout = \"e-m:w-i64:64-n8:16:32:64-S128\"",
                "target triple = \"x86_64-pc-windows-msvc\""
            ]
        );
        assert!(!emit("print(1)").contains("target triple"));
    }

    /// The body of the LLVM function `name`, from `define` to its `}`.
    fn function_body<'a>(ll: &'a str, name: &str) -> &'a str {
        let start = ll
            .find(&format!("@{}(", name))
            .and_then(|i| ll[..i].rfind("define "))
            .expect("function not found");
        let end = ll[start..].find("\n}\n").expect("unterminated function") + start;
        &ll[start..end]
    }

    #[test]
    fn test_every_function_takes_its_arguments_as_an_array() {
        // One signature for all functions, so that a call site need not know
        // how many parameters or results the callee has.
        let ll = emit("local function f(a, b, ...) return a, ... end\nprint(f(1, 2, 3))");
        assert!(
            ll.contains("define i32 @nyk_fn_0_0_f(ptr %env, ptr %args, i32 %argc)"),
            "{}",
            ll
        );
        let f = function_body(&ll, "nyk_fn_0_0_f");
        // `...` starts after the two named parameters.
        assert!(f.contains("%va_base = getelementptr %NykVal, ptr %args, i64 2"));
        assert!(f.contains("@__nyk_ret_buf("), "{}", f);
        assert!(!ll.contains("define %NykVal @nyk_"), "{}", ll);
    }

    #[test]
    fn test_spread_arguments_are_copied_to_the_stack_around_the_call() {
        let ll = emit("local function f(...) return ... end\nprint(f(f(1, 2)))");
        let main = function_body(&ll, "nyk_main");
        assert!(main.contains("@llvm.stacksave.p0()"), "{}", main);
        assert!(main.contains("alloca %NykVal, i64"), "{}", main);
        // One allocation per call that has a spread argument, each freed
        // after its call.
        assert_eq!(main.matches("@llvm.stacksave.p0()").count(), 2, "{}", main);
        assert_eq!(
            main.matches("@llvm.stackrestore.p0(").count(),
            2,
            "{}",
            main
        );
        let save = main.find("@llvm.stacksave.p0()").unwrap();
        let call = save + main[save..].find("call i32 %").unwrap();
        let restore = main.find("@llvm.stackrestore.p0(").unwrap();
        assert!(call < restore, "{}", main);
        // Without a spread there is no dynamic allocation.
        let ll = emit("local function f(a) return a end\nlocal x = f(1)\nprint(x)");
        assert!(!function_body(&ll, "nyk_main").contains("stacksave"));
    }

    #[test]
    fn test_main_starts_the_collector_above_the_program() {
        let ll = emit("print(1)");
        let main = function_body(&ll, "main");
        let init = main.find("@__nyk_gc_init(ptr %stack_base)").unwrap();
        let call = main.find("@nyk_main(").unwrap();
        assert!(init < call, "{}", main);
        assert!(main[call..].lines().next().unwrap().ends_with("noinline"));
    }

    #[test]
    fn test_call_dyn_gets_its_arguments_in_an_entry_block_array() {
        let ll = emit("local v = Vector3.new(8, 1, 8)\nlocal m = require(\"@pkg/janis/khione\")");
        let main = function_body(&ll, "nyk_main");
        let entry = &main[..main.find("bb0:").expect("no bb0")];
        // The calls share one array, sized for the longest list.
        assert!(entry.contains("%argv = alloca [3 x %NykVal]"), "{}", main);
        assert_eq!(main.matches("alloca [").count(), 1, "{}", main);
        assert!(main.contains(", i32 3, ptr %argv)"), "{}", main);
        assert!(main.contains(", i32 1, ptr %argv)"), "{}", main);
        assert!(!main.contains("ptr null)"), "{}", main);
    }

    #[test]
    fn test_known_recursive_function_uses_direct_calls_without_upval_argv_or_ret_buf() {
        let code = "\
local function fib(k)
  if k < 2 then
    return k
  end
  return fib(k - 1) + fib(k - 2)
end
print(fib(10))";
        let ll = emit(code);
        let fib_direct = function_body(&ll, "nyk_fn_0_0_fib.direct");
        assert!(
            fib_direct.contains("call fastcc %NykVal @nyk_fn_0_0_fib.direct(ptr %env, %NykVal"),
            "{}",
            fib_direct
        );
        assert!(!fib_direct.contains("__nyk_upval_get"), "{}", fib_direct);
        assert!(!fib_direct.contains("__nyk_ret_buf"), "{}", fib_direct);
        assert!(!fib_direct.contains("%argv"), "{}", fib_direct);
        // Generic wrapper still exists for indirect callers.
        assert!(
            ll.contains("define i32 @nyk_fn_0_0_fib(ptr %env, ptr %args, i32 %argc)"),
            "{}",
            ll
        );
        // Reassigned locals fall back to dynamic dispatch.
        let dyn_ll = emit(
            "local f = function(x) return x + 1 end\n\
             f = function(x) return x + 2 end\n\
             print(f(5))",
        );
        let main = function_body(&dyn_ll, "nyk_main");
        assert!(!main.contains(".direct("), "{}", main);
    }

    /// The position each place that reads or writes a field by name looks
    /// at first, by the name.
    fn field_site_seeds(ll: &str) -> Vec<(String, u32)> {
        let text_of = |sym: &str| {
            let line = ll
                .lines()
                .find(|l| l.starts_with(&format!("{} = ", sym)))
                .unwrap_or_else(|| panic!("no {}", sym));
            let text = line.split("c\"").nth(1).expect("a string constant");
            let text = text.split('"').next().unwrap();
            text.trim_end_matches("\\00").to_string()
        };
        let seed_of = |sym: &str| {
            let line = ll
                .lines()
                .find(|l| l.starts_with(&format!("{} = internal global i32 ", sym)))
                .unwrap_or_else(|| panic!("no {}", sym));
            line.rsplit(' ').next().unwrap().parse::<u32>().unwrap()
        };
        // The name is a pointer into its constant, made just before.
        let mut constants = std::collections::HashMap::new();
        let mut seeds = Vec::new();
        for line in ll.lines().filter(|l| l.starts_with("  ")) {
            if let Some((tmp, rest)) = line.trim_start().split_once(" = getelementptr ")
                && let Some(sym) = rest.split("ptr ").nth(1)
            {
                constants.insert(tmp, sym.split(',').next().unwrap());
            }
            if !line.contains("@__nyk_get_field(") && !line.contains("@__nyk_set_field(") {
                continue;
            }
            let ptrs: Vec<&str> = line
                .split("ptr ")
                .skip(1)
                .map(|p| p.split([',', ')']).next().unwrap())
                .collect();
            let [name, site] = ptrs[..2] else {
                panic!("{}", line)
            };
            seeds.push((text_of(constants[name]), seed_of(site)));
        }
        seeds
    }

    #[test]
    fn test_field_sites_start_where_the_structs_keep_the_field() {
        let code = "\
struct A { size: number, note: string?, kind: string, name: string }
struct B { kind: string, size: number, flag: boolean, name: string }
struct C { flag: boolean, size: number, name: string }
local function f(t)
    t.name = \"n\"
    return t.size, t.flag, t.note, t.other
end
print(f({}))";
        let ll = compile_source_to_llvm_ir(
            code,
            "t",
            crate::compiler::Options::RUN,
            &LlvmOptions {
                runtime: RuntimeMode::Extern,
                target: None,
                debug: false,
            },
        )
        .expect("compiles");
        // The code that `struct` is lowered to reads fields too (its
        // `__tostring` reads every one), so each name has places of its own
        // there, which start where the ones in `f` do.
        let mut seeds = std::collections::BTreeMap::<String, Vec<u32>>::new();
        for (name, seed) in field_site_seeds(&ll) {
            seeds.entry(name).or_default().push(seed);
        }
        for (name, seed) in [
            // Two of the structs keep `flag`, at 2 and at 0: the first wins.
            ("flag", 0),
            // Where two of the three keep it.
            ("name", 2),
            // The optional field itself is there; `kind` takes its place
            // when it is not.
            ("note", 1),
            ("kind", 0),
            ("other", 0),
            ("size", 1),
            ("__index", 0),
        ] {
            let found = &seeds[name];
            assert!(found.iter().all(|&s| s == seed), "{}: {:?}", name, found);
        }
    }
}
