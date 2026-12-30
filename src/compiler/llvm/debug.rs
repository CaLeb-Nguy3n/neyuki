//! Line tables for native builds, as LLVM debug metadata.
//!
//! Every call in the generated code gets the source line it is on. The
//! runtime reads the tables back when an error that nothing catches ends the
//! program, to print where it happened and the calls that led there (see
//! `crates/nyk_rt/src/trace.rs`). They cost nothing while the program runs.

use std::collections::HashMap;
use std::fmt::Write as _;

/// Marks a function of the program, so the runtime can tell it from its own.
/// Shared with `crates/nyk_rt/src/trace.rs`.
const NAME_PREFIX: &str = "nyk:";

/// Marks the entry point that indirect calls of a function go through. Traces
/// leave it out, but without a line table of its own, LLVM would drop the one
/// of the function when it inlines it there.
const ENTRY_PREFIX: &str = "nyk-entry:";

/// A line of the emitted function text that says which source line the
/// instructions after it belong to; [`DebugInfo::annotate`] removes it.
const LINE_MARK: &str = ";@line ";

/// The number of the first node. The runtime helpers have a few of their own
/// before it.
const BASE: usize = 100;
const UNIT: usize = BASE;
const FUNCTION_TYPE: usize = BASE + 1;
const FIRST_FILE: usize = BASE + 2;

pub struct DebugInfo {
    /// The metadata nodes so far, numbered from [`BASE`]: the compile unit,
    /// the type of every function, the files and then the rest.
    nodes: Vec<String>,
    /// The `DIFile` of each module.
    files: Vec<usize>,
    /// The `DILocation` of each function and line.
    locations: HashMap<(usize, u32), usize>,
}

impl DebugInfo {
    /// `files` names each module's source file.
    pub fn new(files: &[&str]) -> Self {
        let mut info = Self {
            nodes: vec![
                format!(
                    "distinct !DICompileUnit(language: DW_LANG_C99, file: !{FIRST_FILE}, producer: \"neyuki\", \
                 isOptimized: true, runtimeVersion: 0, emissionKind: FullDebug)"
                ),
                "!DISubroutineType(types: !{})".to_string(),
            ],
            files: Vec::new(),
            locations: HashMap::new(),
        };
        for file in files {
            let node = format!("!DIFile(filename: \"{}\", directory: \"\")", escape(file));
            let id = info.add(node);
            info.files.push(id);
        }
        info
    }

    fn add(&mut self, node: String) -> usize {
        self.nodes.push(node);
        BASE + self.nodes.len() - 1
    }

    /// The node of a function of module `module` that starts on `line`.
    pub fn function(&mut self, module: usize, name: Option<&str>, line: u32) -> usize {
        self.subprogram(module, NAME_PREFIX, name, line)
    }

    /// The node of the entry point of such a function.
    pub fn entry(&mut self, module: usize, name: Option<&str>, line: u32) -> usize {
        self.subprogram(module, ENTRY_PREFIX, name, line)
    }

    fn subprogram(&mut self, module: usize, prefix: &str, name: Option<&str>, line: u32) -> usize {
        let file = self.files[module];
        self.add(format!(
            "distinct !DISubprogram(name: \"{}{}\", scope: !{file}, file: !{file}, line: {line}, \
             type: !{FUNCTION_TYPE}, scopeLine: {line}, spFlags: DISPFlagDefinition, unit: !{UNIT})",
            prefix,
            escape(name.unwrap_or("<anonymous>")),
        ))
    }

    fn location(&mut self, function: usize, line: u32) -> usize {
        if let Some(&id) = self.locations.get(&(function, line)) {
            return id;
        }
        let id = self.add(format!("!DILocation(line: {line}, scope: !{function})"));
        self.locations.insert((function, line), id);
        id
    }

    /// Attaches `function` to the definition in `ir`, and to each call in it
    /// the line that the [`line_mark`] before it gives.
    pub fn annotate(&mut self, ir: &str, function: usize, first_line: u32) -> String {
        let mut out = String::with_capacity(ir.len() + ir.len() / 4);
        let mut line = first_line;
        for text in ir.lines() {
            if let Some(mark) = text.strip_prefix(LINE_MARK) {
                line = mark.parse().unwrap_or(line);
                continue;
            }
            if text.starts_with("define ")
                && let Some(head) = text.strip_suffix('{')
            {
                let _ = writeln!(out, "{head}!dbg !{function} {{");
            } else if text.starts_with("  call ") || text.contains(" = call ") {
                let location = self.location(function, line);
                let _ = writeln!(out, "{text}, !dbg !{location}");
            } else {
                out.push_str(text);
                out.push('\n');
            }
        }
        out
    }

    /// The metadata section of the module.
    pub fn finish(&self) -> String {
        let flags = BASE + self.nodes.len();
        let mut out = format!(
            "\n!llvm.dbg.cu = !{{!{UNIT}}}\n!llvm.module.flags = !{{!{}, !{}}}\n",
            flags,
            flags + 1
        );
        for (id, node) in self.nodes.iter().enumerate() {
            let _ = writeln!(out, "!{} = {node}", BASE + id);
        }
        let _ = writeln!(out, "!{flags} = !{{i32 7, !\"Dwarf Version\", i32 4}}");
        let _ = writeln!(
            out,
            "!{} = !{{i32 2, !\"Debug Info Version\", i32 3}}",
            flags + 1
        );
        out
    }
}

pub fn line_mark(line: u32) -> String {
    format!("{LINE_MARK}{line}\n")
}

/// Whether the executable keeps its line tables, in a form the runtime can
/// read: Apple's linker leaves them in the object files, and MSVC's drops
/// them.
pub fn is_supported(triple: &str) -> bool {
    !triple.contains("apple") && !triple.contains("msvc")
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\' {
            out.push(b as char);
        } else {
            let _ = write!(out, "\\{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_get_the_line_of_the_mark_before_them() {
        let mut info = DebugInfo::new(&["dir/a \"b\".nyk"]);
        let function = info.function(0, Some("add"), 3);
        let ir = format!(
            "define i32 @f() {{\nentry:\n  call void @a()\n{}  %1 = call i32 @b()\n  ret i32 %1\n}}\n",
            line_mark(7)
        );
        let out = info.annotate(&ir, function, 3);
        assert_eq!(
            out,
            "define i32 @f() !dbg !103 {\nentry:\n  call void @a(), !dbg !104\n  \
             %1 = call i32 @b(), !dbg !105\n  ret i32 %1\n}\n"
        );
        let nodes = info.finish();
        assert!(nodes.contains("!102 = !DIFile(filename: \"dir/a \\22b\\22.nyk\""));
        assert!(nodes.contains("!104 = !DILocation(line: 3, scope: !103)"));
        assert!(nodes.contains("!105 = !DILocation(line: 7, scope: !103)"));
    }
}
