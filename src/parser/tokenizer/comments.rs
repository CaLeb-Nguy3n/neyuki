//! Comments and doc comments.

use super::scanner::Scanner;
use super::strings::StringEngine;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocComment {
    pub line: usize,
    pub tag: Option<String>,
    pub text: String,
}

pub struct CommentEngine;

impl CommentEngine {
    #[inline(always)]
    pub fn is_comment_start(scanner: &Scanner<'_>, is_at_line_or_whitespace_start: bool) -> bool {
        is_at_line_or_whitespace_start && scanner.starts_with("--")
    }

    /// Whether a `--` directly after a token (no whitespace) is the
    /// decrement statement `x--` rather than a comment. `after` is the
    /// source following the two dashes. Only a name or `]` can be
    /// decremented (`prev_assignable`), and the statement must end right
    /// there: end of line or file, `;`, `}`, `end`, or whitespace and then
    /// a comment. Anything else (`a--b`, `x--[[ note ]]`, `x-- text`) is a
    /// comment.
    pub fn is_decrement(prev_assignable: bool, after: &str) -> bool {
        if !prev_assignable {
            return false;
        }
        let rest = after.trim_start_matches([' ', '\t']);
        let spaced = rest.len() != after.len();
        match rest.chars().next() {
            None | Some('\n' | '\r' | ';' | '}') => true,
            Some('-') => spaced && rest.starts_with("--"),
            Some('e') => {
                rest.starts_with("end")
                    && !rest[3..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_')
            }
            _ => false,
        }
    }

    /// `is_decrement` for code that scans text without tokenizing (the
    /// formatter, the language server): `before` is the source up to the
    /// `--` and `after` the source following it.
    pub fn is_decrement_in(before: &str, after: &str) -> bool {
        let assignable = if before.ends_with(']') {
            true
        } else {
            let word: String = before
                .chars()
                .rev()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let starts_ok = word.chars().next().is_some_and(|c| !c.is_ascii_digit());
            starts_ok && !super::words::WordEngine::is_keyword(&word)
        };
        Self::is_decrement(assignable, after)
    }

    pub fn scan_comment(scanner: &mut Scanner<'_>) -> Option<DocComment> {
        if !scanner.starts_with("--") {
            return None;
        }

        let start_line = scanner.line();
        scanner.advance(); // first '-'
        scanner.advance(); // second '-'

        // Check if doc comment "---"
        let is_doc = scanner.peek() == '-' && scanner.peek_next() != Some('-');
        if is_doc {
            scanner.advance();
        }

        // Check if long bracket comment --[=[ ... ]=]
        if scanner.peek() == '[' {
            let saved = scanner.current_pos();
            if let Ok(content) = StringEngine::scan_long_bracket(scanner) {
                return Some(DocComment {
                    line: start_line,
                    tag: None,
                    text: content,
                });
            } else {
                scanner.restore(saved);
            }
        }

        // Single line comment
        let text_start = scanner.pos();
        while !scanner.is_at_end() && scanner.peek() != '\n' {
            scanner.advance();
        }
        let line_text = scanner.slice_from(text_start).trim();

        let tag = if is_doc && line_text.starts_with('@') {
            let mut parts = line_text.split_whitespace();
            parts.next().map(|t| t.to_string())
        } else {
            None
        };

        Some(DocComment {
            line: start_line,
            tag,
            text: line_text.to_string(),
        })
    }
}
