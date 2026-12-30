//! Where an error that ends the program happened: the program's functions on
//! the stack, with the source lines from the tables the compiler emits
//! (`src/compiler/llvm/debug.rs`).
//!
//! The standard library can read those tables, but offers what it finds only
//! as text, so this parses that text. When there are no tables (macOS, MSVC, a
//! stripped executable) or the text changes, there is just no trace.

/// Starts the name of each function of the program in the tables.
const NAME_PREFIX: &str = "nyk:";

/// How many of the innermost and of the outermost calls a trace shows, as on
/// the VM.
const KEEP: usize = 12;

#[derive(Debug, PartialEq)]
struct Frame {
    function: String,
    file: String,
    line: u32,
}

/// The location and stack trace to print below an error's message, empty when
/// they are not known. The caller must be on the stack that raised it.
pub(crate) fn describe() -> String {
    format(&parse(
        &std::backtrace::Backtrace::force_capture().to_string(),
    ))
}

/// The program's frames in a printed backtrace, innermost first:
///
/// ```text
///   12: nyk:add
///              at ./src/util.nyk:2:5
/// ```
fn parse(backtrace: &str) -> Vec<Frame> {
    let mut frames = Vec::new();
    let mut function = None;
    for line in backtrace.lines() {
        let line = line.trim_start();
        if let Some(place) = line.strip_prefix("at ") {
            let Some(function) = function.take() else {
                continue;
            };
            if let Some((file, line)) = split_place(place) {
                frames.push(Frame {
                    function,
                    file: file.strip_prefix("./").unwrap_or(file).to_string(),
                    line,
                });
            }
        } else {
            function = line
                .split_once(": ")
                .and_then(|(_, name)| name.strip_prefix(NAME_PREFIX))
                .map(str::to_string);
        }
    }
    frames
}

/// Splits `file:line` or `file:line:column`.
fn split_place(place: &str) -> Option<(&str, u32)> {
    let (rest, last) = place.rsplit_once(':')?;
    let last = last.parse().ok()?;
    match rest.rsplit_once(':') {
        Some((file, line)) if line.parse::<u32>().is_ok() => Some((file, line.parse().ok()?)),
        _ => Some((rest, last)),
    }
}

fn format(frames: &[Frame]) -> String {
    let Some(top) = frames.first() else {
        return String::new();
    };
    let mut out = format!("  --> {}:{}\n  = stack backtrace:\n", top.file, top.line);
    let hidden = frames.len().saturating_sub(KEEP * 2);
    let mut index = 0;
    for (at, frame) in frames.iter().enumerate() {
        if hidden > 0 && (KEEP..KEEP + hidden).contains(&at) {
            if at == KEEP {
                out.push_str(&format!("    {index:2}: ... {hidden} more frames\n"));
                index += 1;
            }
            continue;
        }
        out.push_str(&format!(
            "    {index:2}: {} at {}:{}\n",
            frame.function, frame.file, frame.line
        ));
        index += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(function: &str, file: &str, line: u32) -> Frame {
        Frame {
            function: function.to_string(),
            file: file.to_string(),
            line,
        }
    }

    #[test]
    fn only_the_frames_of_the_program_are_kept() {
        let text = "   0: nyk_rt::raise\n             at /rt/src/lib.rs:315:5\n   \
                    1: __nyk_add_slow\n   2: nyk:add\n             at ./src/a.nyk:2:5\n   \
                    3: nyk:main\n             at C:/p/a b.nyk:14\n   4: main\n";
        assert_eq!(
            parse(text),
            [
                frame("add", "src/a.nyk", 2),
                frame("main", "C:/p/a b.nyk", 14)
            ]
        );
        assert_eq!(parse("disabled backtrace"), []);
    }

    #[test]
    fn long_traces_leave_out_the_middle() {
        assert_eq!(format(&[]), "");
        let frames: Vec<Frame> = (0..30).map(|i| frame("f", "a.nyk", i)).collect();
        let text = format(&frames);
        assert!(text.starts_with("  --> a.nyk:0\n  = stack backtrace:\n     0: f at a.nyk:0\n"));
        assert!(text.contains("    12: ... 6 more frames\n    13: f at a.nyk:18\n"));
        assert!(text.ends_with("    24: f at a.nyk:29\n"));
    }
}
