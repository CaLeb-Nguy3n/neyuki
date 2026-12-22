//! File header directives: `--!name` comments before the first line of code.
//!
//! The header is the run of blank and `--` comment lines at the top of a file.
//! Each `--!` line in it names one or more directives, either one per line or
//! as a comma list:
//!
//! ```text
//! --!strict
//! --!importall
//! ```
//!
//! ```text
//! --!strict, importall
//! ```
//!
//! A `--!` line after the first line of code is an ordinary comment.

/// The directives a file's header names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Directives {
    /// `--!importall`: bind every bundled module the file uses.
    pub import_all: bool,
    /// `--!strict` (`Some(true)`) or `--!nonstrict` (`Some(false)`); `None`
    /// leaves the choice to the project.
    pub strict: Option<bool>,
}

/// A malformed header directive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectiveError {
    /// 1-based line of the offending directive.
    pub line: usize,
    pub message: String,
}

/// Reads the directives in `source`'s header.
pub fn parse(source: &str) -> Result<Directives, DirectiveError> {
    let mut found = Directives::default();
    let header = source
        .lines()
        .enumerate()
        .map(|(i, line)| (i + 1, line.trim()))
        .take_while(|(_, line)| line.is_empty() || line.starts_with("--"));
    for (line_no, line) in header {
        let Some(list) = line.strip_prefix("--!") else {
            continue;
        };
        for item in list.split(',') {
            // `--!strict, importall` and `--!strict, --!importall` both read.
            let name = item.trim();
            let name = name.strip_prefix("--!").unwrap_or(name).trim();
            let error = |message: String| DirectiveError {
                line: line_no,
                message,
            };
            match name {
                "importall" => found.import_all = true,
                "strict" | "nonstrict" => {
                    let strict = name == "strict";
                    if found.strict.is_some_and(|prev| prev != strict) {
                        return Err(error(
                            "'--!strict' and '--!nonstrict' contradict each other".to_string(),
                        ));
                    }
                    found.strict = Some(strict);
                }
                "" => return Err(error("empty directive after '--!'".to_string())),
                other => {
                    return Err(error(format!(
                        "unknown directive '--!{}' (known: importall, strict, nonstrict)",
                        other
                    )));
                }
            }
        }
    }
    Ok(found)
}

/// Whether the header asks for `--!importall`. A malformed header names
/// nothing; the compiler reports it.
pub fn has_import_all(source: &str) -> bool {
    parse(source).is_ok_and(|d| d.import_all)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(source: &str) -> Directives {
        parse(source).expect("valid directives")
    }

    #[test]
    fn no_directives() {
        assert_eq!(ok("print(1)"), Directives::default());
        assert_eq!(ok(""), Directives::default());
    }

    #[test]
    fn one_per_line_in_any_order() {
        let d = ok("--!strict\n--!importall\nprint(1)");
        assert!(d.import_all);
        assert_eq!(d.strict, Some(true));
        let d = ok("--!importall\n\n-- note\n--!nonstrict\nprint(1)");
        assert!(d.import_all);
        assert_eq!(d.strict, Some(false));
    }

    #[test]
    fn comma_form() {
        let d = ok("--!strict, importall\nprint(1)");
        assert!(d.import_all);
        assert_eq!(d.strict, Some(true));
        let d = ok("--!importall,nonstrict\n");
        assert!(d.import_all);
        assert_eq!(d.strict, Some(false));
    }

    #[test]
    fn only_the_header_counts() {
        assert_eq!(ok("print(1)\n--!strict"), Directives::default());
        assert!(!has_import_all("print(1)\n--!importall"));
    }

    #[test]
    fn unknown_directive_is_an_error() {
        let err = parse("--!importall now\nreturn fs").unwrap_err();
        assert_eq!(err.line, 1);
        assert!(err.message.contains("unknown directive"));
        assert_eq!(parse("-- ok\n--!stict\n").unwrap_err().line, 2);
        assert!(parse("--!strict,\n").is_err());
        assert!(parse("--!\n").is_err());
    }

    #[test]
    fn strict_and_nonstrict_conflict() {
        assert!(parse("--!strict\n--!nonstrict\n").is_err());
        assert!(parse("--!strict, nonstrict\n").is_err());
        assert!(parse("--!nonstrict\n--!nonstrict\n").is_ok());
    }
}
