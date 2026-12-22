//! `neyuki lint`: reports syntax errors and everything the checker finds
//! (undefined names, const writes, type mismatches, unused and unreachable
//! code), as a readable report or as JSON for editors.

use std::fs;
use std::io::Read;

use crate::dap_json::{Json, render_json};
use crate::diagnostics::diagnostic::Diagnostic;
use crate::diagnostics::emitter::render_report;
use crate::diagnostics::error_code::ErrorCode;
use crate::diagnostics::severity::Severity;
use crate::diagnostics::span::Span;

/// Checks source and returns its diagnostics ordered by position. When the
/// parser recovers from syntax errors, all collected syntax diagnostics are
/// returned together.
pub fn lint_source(source: &str) -> Vec<Diagnostic> {
    lint_source_in(source, "")
}

/// Like `lint_source` for the file `path`. The strict mode is the file's own
/// `--!strict` / `--!nonstrict` header, or else the `[check] strict` setting
/// of the project the file is in.
pub fn lint_source_in(source: &str, path: &str) -> Vec<Diagnostic> {
    let parsed = crate::compiler::parse_with_recovery(source);
    let mut diagnostics = if parsed.errors.is_empty() {
        crate::sema::analyze_for_lint(
            &parsed.stmts,
            source,
            &parsed.spans,
            &parsed.attributes,
            &parsed.matches,
            crate::compiler::is_strict(source, path),
            path,
        )
    } else {
        parsed
            .errors
            .iter()
            .map(crate::parser::ParseError::to_diagnostic)
            .collect()
    };
    diagnostics.sort_by_key(|d| {
        d.primary_label
            .as_ref()
            .map(|l| (l.span.start.line, l.span.start.column))
            .unwrap_or((0, 0))
    });
    diagnostics.dedup_by(|a, b| {
        a.code == b.code
            && a.message == b.message
            && a.primary_label
                .as_ref()
                .map(|l| (l.span.start.line, l.span.start.column))
                == b.primary_label
                    .as_ref()
                    .map(|l| (l.span.start.line, l.span.start.column))
    });
    // Appended after the dedup above, which collapses equal messages and
    // would drop a second identical escape on a nearby line.
    diagnostics.extend(escape_diagnostics(source));
    diagnostics.sort_by_key(|d| {
        d.primary_label
            .as_ref()
            .map(|l| (l.span.start.line, l.span.start.column))
            .unwrap_or((0, 0))
    });
    diagnostics
}

/// Warns about `\xHH` and `\ddd` escapes of 128 and above (`W0006`). Neyuki
/// strings are UTF-8 text, so such an escape names the code point of that
/// value and encodes as two bytes, where Lua would store the single byte.
fn escape_diagnostics(source: &str) -> Vec<Diagnostic> {
    let mut tokenizer = crate::parser::tokenizer::TokenizerEngine::new(source);
    if tokenizer.tokenize().is_err() {
        return Vec::new();
    }
    tokenizer
        .take_escape_warnings()
        .into_iter()
        .map(|warning| {
            let line = warning.line.min(u32::MAX as usize) as u32;
            let col = warning.col.min(u32::MAX as usize) as u32;
            let end = col.saturating_add(warning.escape.len() as u32);
            let bytes = char::from_u32(warning.value).map_or(2, char::len_utf8);
            Diagnostic::warning(format!(
                "escape `{}` is a code point, not a byte",
                warning.escape
            ))
            .with_code(ErrorCode::W0006)
            .with_label(
                Span::single_line(line.max(1), col.max(1), end.max(1)),
                format!("stores U+{:04X} as {} bytes", warning.value, bytes),
            )
            .with_help(format!(
                "write `\\u{{{:X}}}` for that character, or build raw bytes with `buffer`",
                warning.value
            ))
        })
        .collect()
}

/// Turns a parser error such as `[line 4] expected symbol ")"` into a
/// diagnostic on that line.
pub fn syntax_error(err: &str) -> Diagnostic {
    let (line, message) = err
        .strip_prefix("[line ")
        .and_then(|rest| rest.split_once("] "))
        .and_then(|(line, message)| Some((line.parse::<u32>().ok()?, message)))
        .unwrap_or((1, err));
    Diagnostic::error(message)
        .with_code(ErrorCode::E0050)
        .with_label(Span::line(line.max(1)), "syntax error")
}

/// Renders diagnostics as a JSON array of objects with `severity`, `code`,
/// `message`, `line`, `column`, `endLine`, `endColumn` (1-based, end
/// exclusive) and `help` when there is one.
pub fn diagnostics_json(diagnostics: &[Diagnostic]) -> String {
    let items = diagnostics
        .iter()
        .map(|d| {
            let span = d.primary_label.as_ref().map(|l| l.span).unwrap_or_default();
            let mut fields = vec![
                (
                    "severity".to_string(),
                    Json::Str(d.severity.as_str().to_string()),
                ),
                (
                    "code".to_string(),
                    d.code
                        .map(|c| Json::Str(c.as_str().to_string()))
                        .unwrap_or(Json::Null),
                ),
                ("message".to_string(), Json::Str(d.message.clone())),
                ("line".to_string(), Json::Num(span.start.line.max(1) as f64)),
                (
                    "column".to_string(),
                    Json::Num(span.start.column.max(1) as f64),
                ),
                (
                    "endLine".to_string(),
                    Json::Num(span.end.line.max(span.start.line).max(1) as f64),
                ),
                (
                    "endColumn".to_string(),
                    Json::Num(span.end.column.max(span.start.column).max(1) as f64),
                ),
            ];
            if let Some(help) = &d.help {
                fields.push(("help".to_string(), Json::Str(help.clone())));
            }
            Json::Obj(fields)
        })
        .collect();
    render_json(&Json::Arr(items))
}

/// `neyuki lint [--json] [--stdin] <path>`. With `--stdin` the source is read
/// from standard input and `path` only names it. Fails when there are errors.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let json = args.iter().any(|a| a == "--json");
    let stdin = args.iter().any(|a| a == "--stdin");
    let path = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .ok_or("Usage: neyuki lint [--json] [--stdin] <path>")?;
    let source = if stdin {
        let mut source = String::new();
        std::io::stdin()
            .read_to_string(&mut source)
            .map_err(|err| format!("failed to read stdin: {}", err))?;
        source
    } else {
        fs::read_to_string(path).map_err(|err| format!("failed to read '{}': {}", path, err))?
    };

    let diagnostics = lint_source_in(&source, path);
    let has_errors = diagnostics.iter().any(|d| d.severity == Severity::Error);
    if json {
        println!("{}", diagnostics_json(&diagnostics));
    } else if diagnostics.is_empty() {
        println!("No issues found in '{}'.", path);
    } else {
        eprintln!("{}", render_report(path, &source, &diagnostics));
    }
    if has_errors && !json {
        Err(format!("lint found errors in '{}'", path))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_on_byte_escapes_above_ascii() {
        let diags = lint_source(r#"local a = "\x89""#);
        let warning = diags
            .iter()
            .find(|d| d.code == Some(ErrorCode::W0006))
            .expect("W0006 warning");
        assert!(warning.message.contains(r"\x89"));
        let span = warning.primary_label.as_ref().unwrap().span;
        assert_eq!(span.start.line, 1);
        // The backslash sits at column 12 of `local a = "\x89"`.
        assert_eq!(span.start.column, 12);
        assert_eq!(span.end.column, 16);
    }

    #[test]
    fn warns_on_decimal_escapes_above_ascii() {
        let diags = lint_source(r#"local a = "\137""#);
        let warning = diags
            .iter()
            .find(|d| d.code == Some(ErrorCode::W0006))
            .expect("W0006 warning");
        assert!(warning.message.contains(r"\137"));
    }

    #[test]
    fn ascii_and_unicode_escapes_are_quiet() {
        for source in [
            r#"local a = "\x41\65\n\t""#,
            r#"local a = "\u{89}""#,
            r#"local a = [[\x89]]"#,
        ] {
            let diags = lint_source(source);
            assert!(
                !diags.iter().any(|d| d.code == Some(ErrorCode::W0006)),
                "unexpected W0006 for {source}"
            );
        }
    }

    #[test]
    fn repeated_identical_escapes_are_all_reported() {
        let diags = lint_source(
            r#"local a = "\x89"
local b = "\x89""#,
        );
        let count = diags
            .iter()
            .filter(|d| d.code == Some(ErrorCode::W0006))
            .count();
        assert_eq!(count, 2, "both escapes should survive the dedup");
    }

    #[test]
    fn clean_source_has_no_diagnostics() {
        assert!(lint_source("local x = 10\nreturn x + 1").is_empty());
    }

    /// Names of the unused variables reported, with their line and column.
    fn unused(source: &str) -> Vec<(String, u32, u32)> {
        let mut unused: Vec<_> = lint_source(source)
            .iter()
            .filter(|d| d.code == Some(ErrorCode::W0001))
            .map(|d| {
                let span = d.primary_label.as_ref().unwrap().span;
                (d.message.clone(), span.start.line, span.start.column)
            })
            .collect();
        unused.sort();
        unused
    }

    #[test]
    fn match_guards_use_the_names_they_read() {
        let source = "\
enum Shape { Circle(r), Rect(w, h) }
local function area(s)
    match s
        case Shape.Rect(w, h) if w == h: return w ^ 2
        case Shape.Circle(r) if `{t[(r)]}` == \"1\": return 1
        case Shape.Circle(r) if f({ [r] = 1 }) or t:m(-r): return 2
        case other if other.x > 7: return 3
        default: return 0
    end
end
print(area(Shape.Circle(1)))";
        let source = format!("local t, f = {{}}, print\n{source}");
        assert_eq!(unused(&source), []);
    }

    #[test]
    fn functions_in_match_guards_use_the_names_they_read() {
        let source = "\
local r = 0
local function area(s)
    match s
        case Shape.Circle(r) if (function() return r end)() > 3: return 1
        case Shape.Rect(w, h) if (function(w) return w end)(1) > 3: return 2
        default: return r
    end
end
print(area(Shape.Circle(1)))";
        let source = format!("enum Shape {{ Circle(r), Rect(w, h) }}\n{source}");
        let diags = lint_source(&source);
        assert!(
            diags.iter().all(|d| d.code != Some(ErrorCode::E0001)),
            "{diags:?}"
        );
        let at = |name: &str, line, col| (format!("unused variable '{name}'"), line, col);
        assert_eq!(unused(&source), [at("h", 6, 28), at("w", 6, 25)]);
        // `r` hides the outer `r` once, however many locals it is lowered to.
        let shadowed = diags
            .iter()
            .filter(|d| d.code == Some(ErrorCode::W0003) && d.message.contains("'r'"));
        assert_eq!(shadowed.count(), 1);
    }

    #[test]
    fn unused_pattern_names_are_reported_where_they_are() {
        let source = "\
enum Shape { Circle(r), Rect(w, h) }
match Shape.Circle(1)
    case Shape.Circle(r) if 1 > 0: print(1)
    case Shape.Rect(w, h) if w > 1: print(2)
    case Shape.Rect(
        a,
        b
    ): print(a)
    case s: print(3)
end";
        let at = |name: &str, line, col| (format!("unused variable '{name}'"), line, col);
        assert_eq!(
            unused(source),
            [
                at("b", 7, 9),
                at("h", 4, 24),
                at("r", 3, 23),
                at("s", 9, 10)
            ]
        );
    }

    #[test]
    fn reports_unused_locals_where_they_are() {
        let diags = lint_source("local a = 1\nlocal unused = 42\nreturn a");
        let unused = diags
            .iter()
            .find(|d| d.code == Some(ErrorCode::W0001))
            .expect("unused warning");
        let span = unused.primary_label.as_ref().unwrap().span;
        assert_eq!((span.start.line, span.start.column), (2, 7));
    }

    #[test]
    fn reports_undefined_names_and_type_errors_on_their_lines() {
        let diags = lint_source(
            "local x = 1\nprint(y + x)\nlocal function f(): number\n    return \"s\"\nend\nf()",
        );
        let lines: Vec<(Option<ErrorCode>, u32)> = diags
            .iter()
            .map(|d| (d.code, d.primary_label.as_ref().unwrap().span.start.line))
            .collect();
        assert!(lines.contains(&(Some(ErrorCode::E0001), 2)), "{:?}", lines);
        assert!(lines.contains(&(Some(ErrorCode::E0003), 4)), "{:?}", lines);
    }

    #[test]
    fn syntax_errors_keep_their_line() {
        let diags = lint_source("local x = 1\nprint(x\n");
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].code, Some(ErrorCode::E0050));
        assert!(diags[0].primary_label.as_ref().unwrap().span.start.line >= 2);
    }

    fn codes(source: &str) -> Vec<ErrorCode> {
        lint_source(source).iter().filter_map(|d| d.code).collect()
    }

    #[test]
    fn methods_and_fields_declare_no_locals() {
        let source = "local t = {}\n\
            function t.f(self: any): number return 1 end\n\
            function t:g() return 2 end\n\
            return t";
        assert!(codes(source).is_empty(), "{:?}", lint_source(source));
        // The table a method is stored into must still exist.
        assert!(codes("function missing.f() end").contains(&ErrorCode::E0001));
    }

    #[test]
    fn varargs_read_in_an_expression_are_used() {
        assert!(codes("local function f(...: string) return {...} end\nf()").is_empty());
        assert!(codes("local function f(...: any) return 1 end\nf()").contains(&ErrorCode::W0002));
    }

    #[test]
    fn empty_tuple_return_type_allows_bare_return() {
        assert!(codes("local function f(): () return end\nf()").is_empty());
    }

    #[test]
    fn named_types_accept_tables_and_defaults() {
        let source = "local function f(options: Options?): Options\n\
            options = options ?? {}\n\
            return options\n\
            end\nf()";
        assert!(codes(source).is_empty(), "{:?}", lint_source(source));
        // Two different names still don't match.
        let source = "local function f(r: Request): Response return r end\nf({})";
        assert!(codes(source).contains(&ErrorCode::E0003));
        // Nor does a possibly-nil value where nil isn't accepted.
        let source = "local function f(o: Options?): number return o end\nf()";
        assert!(codes(source).contains(&ErrorCode::E0003));
    }

    #[test]
    fn nested_unions_are_flattened_for_assignment() {
        let source = "local function f(x: string | number | nil): string | number\n\
            x = x ?? \"l\"\n\
            return x\n\
            end\nf()";
        assert!(codes(source).is_empty(), "{:?}", lint_source(source));
        let source = "local function f(x: string | number | nil): string | number\n\
            return x\n\
            end\nf()";
        assert!(codes(source).contains(&ErrorCode::E0003));
    }

    #[test]
    fn function_expressions_have_their_own_returns() {
        let source = "local function f(): string\n\
            local cmp = function(a: string, b: string): boolean return a < b end\n\
            cmp(\"a\", \"b\")\n\
            return \"s\"\n\
            end\nf()";
        assert!(codes(source).is_empty(), "{:?}", lint_source(source));
    }

    #[test]
    fn function_expressions_have_their_parameter_types() {
        let ok = "local function f(): (number) -> number\n\
            return function(n: number): number return n end\n\
            end\nf()";
        assert!(codes(ok).is_empty(), "{:?}", lint_source(ok));
        let variadic = "local function f(): (...any) -> number\n\
            return function(...: any): number return select(\"#\", ...) end\n\
            end\nf()";
        assert!(codes(variadic).is_empty(), "{:?}", lint_source(variadic));
        let wrong = "local function f(): (number) -> number\n\
            return function(a: number, b: number): number return a + b end\n\
            end\nf()";
        assert!(codes(wrong).contains(&ErrorCode::E0003));
    }

    #[test]
    fn trailing_optional_arguments_may_be_left_out() {
        let decl = "local function f(a: string, b: string?) return a .. (b ?? \"\") end\n";
        assert!(codes(&format!("{}f(\"x\")", decl)).is_empty());
        assert!(codes(&format!("{}f(\"x\", \"y\")", decl)).is_empty());
        assert!(codes(&format!("{}f()", decl)).contains(&ErrorCode::E0004));
        assert!(codes(&format!("{}f(\"x\", \"y\", \"z\")", decl)).contains(&ErrorCode::E0004));
    }

    #[test]
    fn bundled_libraries_lint_clean() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/lib");
        let mut checked = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "nyk") {
                let source = std::fs::read_to_string(&path).unwrap();
                let diags = lint_source(&source);
                assert!(
                    diags.is_empty(),
                    "{}",
                    render_report(&path.display().to_string(), &source, &diags)
                );
                checked += 1;
            }
        }
        assert!(checked > 0);
    }

    #[test]
    fn json_output_is_an_array_of_positions() {
        let json = diagnostics_json(&lint_source("local unused = 1"));
        assert!(
            json.starts_with('[') && json.contains("\"code\":\"W0001\""),
            "{}",
            json
        );
        assert!(json.contains("\"line\":1"), "{}", json);
    }

    #[test]
    fn lint_reports_multiple_syntax_errors_together() {
        let source = "local = 1\nlocal ok = 2\nlocal y = +\nprint(ok)\n";
        let diags = lint_source(source);
        assert!(
            diags.len() >= 2,
            "expected multiple syntax errors, got: {:?}",
            diags
        );
        let lines: Vec<u32> = diags
            .iter()
            .filter_map(|d| d.primary_label.as_ref().map(|l| l.span.start.line))
            .collect();
        assert!(lines.contains(&1), "{:?}", lines);
        assert!(lines.iter().any(|&l| l >= 3), "{:?}", lines);
    }

    #[test]
    fn attributes_allow_and_deprecated_work_in_lint() {
        let source = "\
@allow(unused)
local kept = 1
local x = 10
if true then
    @allow(shadow)
    local x = 20
    @allow(unused)
    local _y = x
end
@deprecated(\"use new_fn\")
local function old_fn(): int
    return x
end
print(old_fn())
";
        let diags = lint_source(source);
        assert!(
            !diags.iter().any(|d| d.code == Some(ErrorCode::W0001)),
            "unexpected unused warning: {:?}",
            diags
        );
        assert!(
            !diags.iter().any(|d| d.code == Some(ErrorCode::W0003)),
            "unexpected shadow warning: {:?}",
            diags
        );
        let dep = diags
            .iter()
            .find(|d| d.code == Some(ErrorCode::W0008))
            .expect("expected deprecation warning");
        assert!(dep.message.contains("old_fn"));
        assert!(dep.message.contains("use new_fn"));
        assert!(
            !diags.iter().any(|d| d.code == Some(ErrorCode::W0005)),
            "deprecation must not be tagged as a redundant operation: {:?}",
            diags
        );
    }

    #[test]
    fn destructured_names_are_reported_where_they_are() {
        let source = "\
local point = { x = 1, y = 2 }
local { x, y as why } = point
print(x)";
        let at = |name: &str, line, col| (format!("unused variable '{name}'"), line, col);
        // The hidden local the value is read into is never reported.
        assert_eq!(unused(source), [at("why", 2, 17)]);

        let used = "\
local point = { x = 1, y = 2 }
local { x, y as why = 3 } = point
print(x, why)";
        assert_eq!(unused(used), []);
        assert!(lint_source(used).is_empty(), "{:?}", lint_source(used));
    }

    #[test]
    fn destructured_names_shadow_and_are_typed() {
        let source = "\
local x = 1
do
    local { x } = { x = 2 }
    print(x)
end
print(x)";
        let diags = lint_source(source);
        let shadowed = diags
            .iter()
            .filter(|d| d.code == Some(ErrorCode::W0003) && d.message.contains("'x'"));
        assert_eq!(shadowed.count(), 1, "{diags:?}");

        let typed = "local p = { x = 1 }\nlocal { x: string } = p\nprint(x)";
        assert!(
            lint_source(typed)
                .iter()
                .any(|d| d.code == Some(ErrorCode::E0003)),
            "a name takes the type of the field"
        );
        let fine = "local p = { x = 1 }\nlocal { x: number } = p\nprint(x)";
        assert!(lint_source(fine).is_empty(), "{:?}", lint_source(fine));
    }

    #[test]
    fn destructured_parameters_and_loop_names_are_checked() {
        let source = "\
local function f({ a, b as bee })
    return a
end
print(f({ a = 1 }))
for _, { x, y } in ipairs({}) do
    print(x)
end";
        let at = |name: &str, line, col| (format!("unused variable '{name}'"), line, col);
        assert_eq!(unused(source), [at("bee", 1, 28), at("y", 5, 13)]);

        let used = "\
local function f({ a, b }): number
    return a + b
end
print(f({ a = 1, b = 2 }))
for _, { x } in ipairs({}) do
    print(x)
end";
        assert!(lint_source(used).is_empty(), "{:?}", lint_source(used));

        let shadow = "local x = 1\nlocal function f({ x }) return x end\nprint(x, f({}))";
        assert!(
            lint_source(shadow)
                .iter()
                .any(|d| d.code == Some(ErrorCode::W0003) && d.message.contains("'x'")),
            "{:?}",
            lint_source(shadow)
        );
    }

    #[test]
    fn invalid_attributes_have_their_own_code() {
        let source = "@allow
local a = 1
@deprecated(42)
local function f() end
print(a, f)
";
        let diags = lint_source(source);
        let invalid: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(ErrorCode::W0007))
            .collect();
        assert_eq!(invalid.len(), 2, "{:?}", diags);
        assert!(
            !diags.iter().any(|d| d.code == Some(ErrorCode::W0005)),
            "{:?}",
            diags
        );
    }
}
