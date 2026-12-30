//! Source code formatter for Neyuki (`neyuki fmt`).
//!
//! # Architecture
//!
//! The formatter operates using a stateful line-and-block indentation engine:
//! - Handles nested blocks (`function`, `if`/`elseif`/`else`, `for`, `while`,
//!   `do`, `repeat`/`until`, `enum`, `match`/`case`/`default`).
//! - Tracks multi-line statement headers (`if` conditions spanning lines until `then`,
//!   `for`/`while` headers spanning lines until `do`) with continuation indentation.
//! - Tracks multi-line delimiter pairs (`( )`, `[ ]`, `{ }`); a `{` that opens a
//!   block body (`if x {`, `function f() {`) indents like any other brace, in
//!   place of the `then`/`do`/`end` keywords.
//! - Preserves raw multiline strings (`[=*[...]=*]`) and multiline comments (`--[=*[...]=*]`) verbatim.
//! - Whitespace inside single-line expressions is preserved to protect custom tabular alignments.
//! - Every formatting operation verifies that the token stream (`kind` and `value`) and
//!   parsed syntax are 100% identical to the original source.

mod blocks;

use std::fs;
use std::path::{Path, PathBuf};

use crate::pkg::manifest::{BlockStyle, PackageManifest};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockKind {
    /// `braced` for `match x { ... }`, which closes with `}` instead of `end`.
    Match {
        has_case: bool,
        braced: bool,
    },
    Normal,
    /// An `if` expression whose `else` (or else-branch value) is on a later
    /// line. `open` counts `if`s still waiting for an `else` expression;
    /// `awaiting_else` is true right after a bare `else` line.
    ExprIf {
        open: usize,
        awaiting_else: bool,
    },
    PendingIf,
    PendingLoop,
    Paren {
        adds_indent: bool,
    },
    /// A function's parameter list left open on the header line. Its level
    /// becomes the body's level when the `)` closes it, unless the body is
    /// a brace block, whose `{` adds the level itself.
    Params,
    Bracket {
        adds_indent: bool,
    },
    Brace {
        adds_indent: bool,
        is_block: bool,
    },
}

#[derive(Clone, Copy)]
struct LineFlags {
    has_block_brace: bool,
    opens_brace_block: bool,
    opens_match_brace: bool,
    opens_match_end: bool,
    fn_is_braced: bool,
}

/// Checks whether a line starts with a specific keyword at a word boundary.
fn starts_with_keyword(line: &str, kw: &str) -> bool {
    if !line.starts_with(kw) {
        return false;
    }
    let rest = &line[kw.len()..];
    rest.is_empty() || !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
}

fn find_keyword_pos(s: &str, kw: &str) -> Option<usize> {
    let mut start = 0;
    while let Some(idx) = s[start..].find(kw) {
        let abs_idx = start + idx;
        let before_ok = abs_idx == 0
            || !s[..abs_idx].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        let after_idx = abs_idx + kw.len();
        let after_ok = after_idx == s.len()
            || !s[after_idx..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        if before_ok && after_ok {
            return Some(abs_idx);
        }
        start = abs_idx + kw.len();
    }
    None
}

fn has_word_after(s: &str, pos: usize, word: &str) -> bool {
    if pos >= s.len() {
        false
    } else {
        has_word(&s[pos..], word)
    }
}

/// Counts `if` and `else` words on a stripped line (ignoring member names
/// like `t.if` / `t.else`). An `else` with text after it counts in `elses`; a
/// trailing bare `else` sets `bare_else`.
fn count_if_else(s: &str) -> (usize, usize, bool) {
    let (mut ifs, mut elses, mut bare_else) = (0, 0, false);
    let mut word_start: Option<usize> = None;
    let mut check = |start: usize, end: usize| {
        let trimmed_before = s[..start].trim_end();
        if trimmed_before.ends_with('.')
            || (trimmed_before.ends_with(':') && s[..start].ends_with(':'))
        {
            return;
        }
        match &s[start..end] {
            "if" => {
                ifs += 1;
                bare_else = false;
            }
            "else" => {
                if s[end..].trim().is_empty() {
                    bare_else = true;
                } else {
                    elses += 1;
                    bare_else = false;
                }
            }
            _ => {}
        }
    };
    for (i, c) in s.char_indices() {
        if c.is_ascii_alphanumeric() || c == '_' {
            word_start.get_or_insert(i);
        } else if let Some(start) = word_start.take() {
            check(start, i);
        }
    }
    if let Some(start) = word_start {
        check(start, s.len());
    }
    (ifs, elses, bare_else)
}

/// Whether a stripped line ends with an operator that continues an expression
/// onto the next line (excluding `++`, `--`, and `...`).
fn ends_with_expr_continuation(s: &str) -> bool {
    let t = s.trim_end();
    if t.is_empty() || t.ends_with("++") || t.ends_with("--") {
        return false;
    }
    if t.ends_with([
        '+', '-', '*', '/', '%', '^', '&', '|', '~', '<', '>', '=', '?', ',',
    ]) || (t.ends_with("..") && !t.ends_with("..."))
    {
        return true;
    }
    let last_word = t
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    let word_start = t.len() - last_word.len();
    let after_member = t[..word_start].trim_end().ends_with(['.', ':']);
    !after_member && matches!(last_word, "and" | "or" | "not")
}

/// Whether the text before an `if` keyword places that `if` in expression
/// position (`=`, `(`, `[`, `,`, `return`, operator, or a table `{`).
fn precedes_expr_if(before: &str, has_block_brace: bool) -> bool {
    let t = before.trim_end();
    if t.is_empty() {
        return false;
    }
    if t.ends_with('{') {
        return !has_block_brace;
    }
    if t.ends_with([
        '=', '(', '[', ',', '+', '-', '*', '/', '%', '^', '&', '|', '~', '<', '>', '?', '#',
    ]) || (t.ends_with("..") && !t.ends_with("..."))
    {
        return true;
    }
    let last_word = t
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    let word_start = t.len() - last_word.len();
    let after_member = t[..word_start].trim_end().ends_with(['.', ':']);
    !after_member && matches!(last_word, "return" | "and" | "or" | "not")
}

fn pop_finished_expr_ifs(block_stack: &mut Vec<BlockKind>, indent_level: &mut usize) {
    while matches!(
        block_stack.last(),
        Some(BlockKind::ExprIf {
            open: 0,
            awaiting_else: false,
        })
    ) {
        block_stack.pop();
        *indent_level = indent_level.saturating_sub(1);
    }
}

fn apply_closers(
    closers: &[char],
    has_block_brace: bool,
    block_stack: &mut Vec<BlockKind>,
    indent_level: &mut usize,
) {
    for &closer in closers {
        match (closer, block_stack.last()) {
            ('}', Some(BlockKind::Brace { adds_indent, .. }))
            | (')', Some(BlockKind::Paren { adds_indent }))
            | (']', Some(BlockKind::Bracket { adds_indent })) => {
                if *adds_indent {
                    *indent_level = indent_level.saturating_sub(1);
                }
                block_stack.pop();
            }
            (')', Some(BlockKind::Params)) => {
                if has_block_brace {
                    *indent_level = indent_level.saturating_sub(1);
                }
                block_stack.pop();
                if has_block_brace && matches!(block_stack.last(), Some(BlockKind::Normal)) {
                    block_stack.pop();
                }
            }
            (
                '}',
                Some(BlockKind::Match {
                    has_case,
                    braced: true,
                }),
            ) => {
                *indent_level = indent_level.saturating_sub(1 + usize::from(*has_case));
                block_stack.pop();
            }
            _ => {}
        }
    }
}

fn push_openers(
    openers: Vec<char>,
    opens_brace_block: bool,
    has_block_brace: bool,
    block_stack: &mut Vec<BlockKind>,
    indent_level: &mut usize,
) {
    // Several delimiters left open on one line (`f(t, {`) indent their
    // contents once: only the innermost adds a level, and the outer ones
    // close at the line's own level.
    let innermost = openers.len().saturating_sub(1);
    for (i, open) in openers.into_iter().enumerate() {
        let adds_indent = i == innermost;
        let is_block = open == '{'
            && if adds_indent {
                opens_brace_block
            } else {
                has_block_brace
            };
        block_stack.push(delimiter_frame(open, adds_indent, is_block));
        *indent_level += usize::from(adds_indent);
    }
}

fn push_expr_if_tail(
    stripped: &str,
    openers: &mut Vec<char>,
    flags: LineFlags,
    block_stack: &mut Vec<BlockKind>,
    indent_level: &mut usize,
) {
    if flags.opens_match_brace {
        openers.pop();
        for open in openers.drain(..) {
            block_stack.push(delimiter_frame(open, false, false));
        }
        block_stack.push(BlockKind::Match {
            has_case: false,
            braced: true,
        });
        *indent_level += 1;
        return;
    }
    if flags.opens_match_end {
        for open in openers.drain(..) {
            block_stack.push(delimiter_frame(open, false, false));
        }
        block_stack.push(BlockKind::Match {
            has_case: false,
            braced: false,
        });
        *indent_level += 1;
        return;
    }
    let fn_opt = find_keyword_pos(stripped, "function");
    let opens_fn = fn_opt.is_some_and(|pos| {
        if flags.fn_is_braced {
            count_unmatched(&stripped[pos + 8..], '{', '}') > 0
        } else {
            !has_word_after(stripped, pos + 8, "end")
        }
    });
    if opens_fn {
        let fn_pos = fn_opt.expect("opens_fn implies a `function` keyword");
        for open in scan_delimiters(&stripped[..fn_pos]).1 {
            block_stack.push(delimiter_frame(open, false, false));
        }
        let after_fn = scan_delimiters(&stripped[fn_pos + 8..]).1;
        let params_open = !flags.fn_is_braced && after_fn.first() == Some(&'(');
        if !flags.fn_is_braced {
            block_stack.push(BlockKind::Normal);
            *indent_level += usize::from(!params_open);
        }
        let after_last = after_fn.len().saturating_sub(1);
        for (i, open) in after_fn.into_iter().enumerate() {
            if params_open && i == 0 {
                block_stack.push(BlockKind::Params);
            } else {
                let is_block = open == '{'
                    && if i == after_last {
                        flags.opens_brace_block
                    } else {
                        flags.has_block_brace
                    };
                block_stack.push(delimiter_frame(open, true, is_block));
            }
            *indent_level += 1;
        }
        openers.clear();
        return;
    }
    let remaining = std::mem::take(openers);
    push_openers(
        remaining,
        flags.opens_brace_block,
        flags.has_block_brace,
        block_stack,
        indent_level,
    );
}

fn count_unmatched(s: &str, open: char, close: char) -> usize {
    let mut depth: usize = 0;
    for c in s.chars() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth = depth.saturating_sub(1);
        }
    }
    depth
}

/// Scans a stripped line's delimiters in source order. Returns the closers
/// that match nothing earlier on the line (they close frames opened on
/// previous lines), and the openers still unclosed at the end of the line,
/// both in the order they appear.
fn scan_delimiters(s: &str) -> (Vec<char>, Vec<char>) {
    let mut closers = Vec::new();
    let mut openers: Vec<char> = Vec::new();
    for c in s.chars() {
        let open = match c {
            '(' | '{' | '[' => {
                openers.push(c);
                continue;
            }
            ')' => '(',
            '}' => '{',
            ']' => '[',
            _ => continue,
        };
        if openers.last() == Some(&open) {
            openers.pop();
        } else if openers.is_empty() {
            closers.push(c);
        }
    }
    (closers, openers)
}

fn delimiter_frame(open: char, adds_indent: bool, is_block: bool) -> BlockKind {
    match open {
        '(' => BlockKind::Paren { adds_indent },
        '[' => BlockKind::Bracket { adds_indent },
        _ => BlockKind::Brace {
            adds_indent,
            is_block,
        },
    }
}

/// Formats a Neyuki source string and writes every block in `style`
/// (`then`/`do` ... `end` or braces). A block that can't be converted safely
/// keeps its spelling.
pub fn format_source_styled(source: &str, style: BlockStyle) -> Result<String, String> {
    crate::compiler::parse(source)
        .map_err(|err| format!("cannot format invalid source: {}", err))?;
    let converted = blocks::convert_blocks(source, style);
    if converted != source
        && let Ok(formatted) = format_source(&converted)
    {
        return Ok(formatted);
    }
    format_source(source)
}

/// The `[fmt] block_style` of the nearest `neyuki.toml` above `file`, or
/// `then-end` when there is none.
pub fn manifest_block_style(file: &Path) -> Result<BlockStyle, String> {
    let file = std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf());
    let mut dir = file.parent();
    while let Some(current) = dir {
        let manifest: PathBuf = current.join("neyuki.toml");
        if manifest.is_file() {
            let text = fs::read_to_string(&manifest)
                .map_err(|e| format!("failed to read {}: {}", manifest.display(), e))?;
            let parsed = PackageManifest::parse(&text)
                .map_err(|e| format!("{}: {}", manifest.display(), e))?;
            return Ok(parsed.fmt.block_style.unwrap_or_default());
        }
        dir = current.parent();
    }
    Ok(BlockStyle::default())
}

/// Formats a Neyuki source string.
pub fn format_source(source: &str) -> Result<String, String> {
    // 1. Verify syntax before attempting to format and collect parser-derived
    // block hints so table calls (`Vector { x = 1 }`, `f { x = 1 }`) are never
    // mistaken for brace blocks.
    crate::compiler::parse(source)
        .map_err(|err| format!("cannot format invalid source: {}", err))?;
    let hints = crate::parser::fmt_hints(source)
        .map_err(|err| format!("cannot format invalid source: {}", err))?;

    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut out = String::new();
    let mut prev_was_empty = false;
    let mut multiline_closer: Option<String> = None;
    let mut block_stack: Vec<BlockKind> = Vec::new();
    let mut indent_level: usize = 0;

    for (line_idx, line) in source.lines().enumerate() {
        let line_no = line_idx + 1;
        // If inside a multiline raw string or long comment, preserve verbatim
        if let Some(ref closer) = multiline_closer {
            out.push_str(line);
            out.push_str(newline);
            if let Some(pos) = line.find(closer) {
                let after = &line[pos + closer.len()..];
                multiline_closer = find_unclosed_multiline(after);
            }
            continue;
        }

        let trimmed = line.trim();

        if trimmed.is_empty() {
            if !prev_was_empty && !out.is_empty() {
                out.push_str(newline);
                prev_was_empty = true;
            }
            continue;
        }
        prev_was_empty = false;

        let stripped = strip_strings_and_comments(trimmed);
        // Brace blocks (`if x {`) take the place of `then`/`do`/`end`, so the
        // keyword-driven blocks below stand aside for them.
        let flags = LineFlags {
            has_block_brace: hints.block_brace_lines.contains(&line_no),
            opens_brace_block: hints.opens_brace_block_lines.contains(&line_no),
            opens_match_brace: hints.opens_match_brace_lines.contains(&line_no),
            opens_match_end: hints.opens_match_end_lines.contains(&line_no),
            fn_is_braced: hints.braced_fn_lines.contains(&line_no),
        };
        let has_block_brace = flags.has_block_brace;

        let is_case_or_default = (starts_with_keyword(trimmed, "case")
            || starts_with_keyword(trimmed, "default"))
            && trimmed.ends_with(':');

        // `else` and `elseif` lines of an `if` expression that began on an
        // earlier line stay at the expression's indentation.
        let continues_expr_if = matches!(block_stack.last(), Some(BlockKind::ExprIf { .. }))
            && (starts_with_keyword(trimmed, "else") || starts_with_keyword(trimmed, "elseif"));
        let completes_expr_if_else = !continues_expr_if
            && !stripped.trim().is_empty()
            && matches!(
                block_stack.last(),
                Some(BlockKind::ExprIf {
                    awaiting_else: true,
                    ..
                })
            );

        let starts_with_closer = starts_with_keyword(trimmed, "end")
            || starts_with_keyword(trimmed, "until")
            || trimmed.starts_with('}')
            || trimmed.starts_with(')')
            || trimmed.starts_with(']');

        let is_else_or_elseif =
            starts_with_keyword(trimmed, "else") || starts_with_keyword(trimmed, "elseif");

        // Calculate current line indentation:
        let current_indent = if is_case_or_default {
            if let Some(BlockKind::Match { has_case: true, .. }) = block_stack.last() {
                indent_level.saturating_sub(1)
            } else {
                indent_level
            }
        } else if continues_expr_if || completes_expr_if_else {
            indent_level
        } else if starts_with_closer {
            match block_stack.last() {
                Some(BlockKind::Match {
                    has_case: true,
                    braced,
                }) if (*braced && trimmed.starts_with('}'))
                    || (!*braced && starts_with_keyword(trimmed, "end")) =>
                {
                    indent_level.saturating_sub(2)
                }
                Some(BlockKind::Paren { adds_indent: false }) if trimmed.starts_with(')') => {
                    indent_level
                }
                Some(BlockKind::Brace {
                    adds_indent: false, ..
                }) if trimmed.starts_with('}') => indent_level,
                Some(BlockKind::Bracket { adds_indent: false }) if trimmed.starts_with(']') => {
                    indent_level
                }
                _ => indent_level.saturating_sub(1),
            }
        } else if is_else_or_elseif && !has_block_brace {
            indent_level.saturating_sub(1)
        } else {
            indent_level
        };

        // Emit indentation (4 spaces per level)
        let spaces = "    ".repeat(current_indent);
        out.push_str(&spaces);

        // Normalize spacing on the line
        let normalized_line = normalize_line_spacing(trimmed);
        out.push_str(&normalized_line);
        out.push_str(newline);

        // Check if a multiline raw string or comment started on this line
        if let Some(closer) = find_unclosed_multiline(trimmed) {
            multiline_closer = Some(closer);
        }

        // Update block stack and indentation for subsequent lines
        if is_case_or_default {
            if let Some(BlockKind::Match { has_case, .. }) = block_stack.last_mut()
                && !*has_case
            {
                *has_case = true;
                indent_level += 1;
            }
        } else if continues_expr_if {
            let (closers, mut openers) = scan_delimiters(&stripped);
            let (ifs, mut elses, mut bare_else) = count_if_else(&stripped);
            if !bare_else && elses > 0 && ends_with_expr_continuation(&stripped) {
                elses -= 1;
                bare_else = true;
            }
            if let Some(BlockKind::ExprIf {
                open,
                awaiting_else,
            }) = block_stack.last_mut()
            {
                *open = (*open + ifs).saturating_sub(elses);
                *awaiting_else = bare_else;
            }
            push_expr_if_tail(
                &stripped,
                &mut openers,
                flags,
                &mut block_stack,
                &mut indent_level,
            );
            pop_finished_expr_ifs(&mut block_stack, &mut indent_level);
            apply_closers(
                &closers,
                has_block_brace,
                &mut block_stack,
                &mut indent_level,
            );
            if !ends_with_expr_continuation(&stripped) {
                pop_finished_expr_ifs(&mut block_stack, &mut indent_level);
            }
        } else if completes_expr_if_else {
            let (closers, mut openers) = scan_delimiters(&stripped);
            let (ifs, mut elses, mut bare_else) = count_if_else(&stripped);
            if !bare_else && elses > 0 && ends_with_expr_continuation(&stripped) {
                elses -= 1;
                bare_else = true;
            }
            let continues_plain =
                ifs == 0 && elses == 0 && !bare_else && ends_with_expr_continuation(&stripped);
            if let Some(BlockKind::ExprIf {
                open,
                awaiting_else,
            }) = block_stack.last_mut()
            {
                if continues_plain {
                    *awaiting_else = true;
                } else {
                    *open = (*open + ifs).saturating_sub(elses + 1);
                    *awaiting_else = bare_else;
                }
            }
            push_expr_if_tail(
                &stripped,
                &mut openers,
                flags,
                &mut block_stack,
                &mut indent_level,
            );
            pop_finished_expr_ifs(&mut block_stack, &mut indent_level);
            apply_closers(
                &closers,
                has_block_brace,
                &mut block_stack,
                &mut indent_level,
            );
            if !ends_with_expr_continuation(&stripped) {
                pop_finished_expr_ifs(&mut block_stack, &mut indent_level);
            }
        } else {
            // 1. Check if this line satisfies any pending headers (then / do)
            if has_word(&stripped, "then")
                && let Some(BlockKind::PendingIf) = block_stack.last()
            {
                block_stack.pop();
                if !has_word(&stripped, "end") {
                    block_stack.push(BlockKind::Normal);
                } else {
                    indent_level = indent_level.saturating_sub(1);
                }
            }
            if has_word(&stripped, "do")
                && let Some(BlockKind::PendingLoop) = block_stack.last()
            {
                block_stack.pop();
                if !has_word(&stripped, "end") {
                    block_stack.push(BlockKind::Normal);
                } else {
                    indent_level = indent_level.saturating_sub(1);
                }
            }
            // A header spanning lines can also end in a block `{`, which is
            // counted with the other braces below.
            if has_block_brace
                && matches!(
                    block_stack.last(),
                    Some(BlockKind::PendingIf | BlockKind::PendingLoop)
                )
            {
                block_stack.pop();
                indent_level = indent_level.saturating_sub(1);
            }

            // 2. Check closing keywords
            if starts_with_keyword(trimmed, "end") {
                if let Some(top) = block_stack.pop() {
                    match top {
                        BlockKind::Match { has_case: true, .. } => {
                            indent_level = indent_level.saturating_sub(2);
                        }
                        BlockKind::Match {
                            has_case: false, ..
                        }
                        | BlockKind::Normal => {
                            indent_level = indent_level.saturating_sub(1);
                        }
                        BlockKind::Paren { adds_indent }
                        | BlockKind::Brace { adds_indent, .. }
                        | BlockKind::Bracket { adds_indent } => {
                            if adds_indent {
                                indent_level = indent_level.saturating_sub(1);
                            }
                        }
                        _ => {
                            indent_level = indent_level.saturating_sub(1);
                        }
                    }
                }
            } else if starts_with_keyword(trimmed, "until") {
                block_stack.pop();
                indent_level = indent_level.saturating_sub(1);
            }

            // 3. Delimiters closed on this line, in source order, so `})`
            // closes the `{` before the `(` it sits inside.
            let (closers, mut openers) = scan_delimiters(&stripped);
            apply_closers(
                &closers,
                has_block_brace,
                &mut block_stack,
                &mut indent_level,
            );

            // 4. Check for starting multi-line headers or blocks
            let in_expr_container = matches!(
                block_stack.last(),
                Some(
                    BlockKind::Paren { .. }
                        | BlockKind::Bracket { .. }
                        | BlockKind::Brace {
                            is_block: false,
                            ..
                        }
                        | BlockKind::ExprIf { .. }
                )
            );
            let is_if_start = !in_expr_container
                && (starts_with_keyword(trimmed, "if")
                    || (starts_with_keyword(trimmed, "elseif") && !has_word(&stripped, "then")));
            let is_loop_start = (starts_with_keyword(trimmed, "for")
                || starts_with_keyword(trimmed, "while"))
                && !has_word(&stripped, "do")
                && !has_block_brace;

            if is_if_start && !has_word(&stripped, "then") && !has_block_brace {
                if starts_with_keyword(trimmed, "elseif")
                    && let Some(BlockKind::Normal) = block_stack.last()
                {
                    block_stack.pop();
                    indent_level = indent_level.saturating_sub(1);
                }
                block_stack.push(BlockKind::PendingIf);
                indent_level += 1;
            } else if is_loop_start {
                block_stack.push(BlockKind::PendingLoop);
                indent_level += 1;
            } else {
                let fn_opt = find_keyword_pos(&stripped, "function");
                let opens_fn = fn_opt.is_some_and(|pos| {
                    if flags.fn_is_braced {
                        count_unmatched(&stripped[pos + 8..], '{', '}') > 0
                    } else {
                        !has_word_after(&stripped, pos + 8, "end")
                    }
                });

                if opens_fn {
                    let fn_pos = fn_opt.expect("opens_fn implies a `function` keyword");
                    let before_fn = &stripped[..fn_pos];
                    // Push enclosing delimiters before callback (no extra
                    // indent), innermost last.
                    for open in scan_delimiters(before_fn).1 {
                        block_stack.push(delimiter_frame(open, false, false));
                    }

                    // Push function block; a brace body is pushed with the
                    // braces after `function`. A parameter list left open
                    // (`function f(`) indents the parameters one level and
                    // hands that level to the body when it closes.
                    let after_fn = scan_delimiters(&stripped[fn_pos + 8..]).1;
                    let params_open = !flags.fn_is_braced && after_fn.first() == Some(&'(');
                    if !flags.fn_is_braced {
                        block_stack.push(BlockKind::Normal);
                        indent_level += usize::from(!params_open);
                    }

                    // Delimiters opened after function
                    let after_last = after_fn.len().saturating_sub(1);
                    for (i, open) in after_fn.into_iter().enumerate() {
                        if params_open && i == 0 {
                            block_stack.push(BlockKind::Params);
                        } else {
                            let is_block = open == '{'
                                && if i == after_last {
                                    flags.opens_brace_block
                                } else {
                                    has_block_brace
                                };
                            block_stack.push(delimiter_frame(open, true, is_block));
                        }
                        indent_level += 1;
                    }
                } else {
                    // An `if` in expression position has no `end`, and opens a
                    // frame only when its `else` expression is on a later line.
                    let (ifs, mut elses, mut bare_else) = count_if_else(&stripped);
                    if !bare_else && elses > 0 && ends_with_expr_continuation(&stripped) {
                        elses -= 1;
                        bare_else = true;
                    }
                    let leading_if = starts_with_keyword(trimmed, "if");
                    let in_case_line = starts_with_keyword(trimmed, "case")
                        || starts_with_keyword(trimmed, "default");
                    let expr_if_pos = if leading_if && in_expr_container {
                        Some(0)
                    } else if !leading_if && !in_case_line {
                        find_keyword_pos(&stripped, "if")
                            .filter(|&pos| precedes_expr_if(&stripped[..pos], has_block_brace))
                    } else {
                        None
                    };
                    let if_is_expression =
                        expr_if_pos.is_some() || (in_case_line && ifs > 0 && ifs == elses);
                    let opens_expr_if = expr_if_pos.is_some()
                        && (ifs > elses || bare_else)
                        && !has_word(&stripped, "end")
                        && !has_block_brace
                        && !is_else_or_elseif;
                    let opens_normal_block = (has_word(&stripped, "if")
                        && !if_is_expression
                        && !has_word(&stripped, "elseif")
                        && has_word(&stripped, "then")
                        && !has_word(&stripped, "end"))
                        || (has_word(&stripped, "for")
                            && has_word(&stripped, "do")
                            && !has_word(&stripped, "end"))
                        || (has_word(&stripped, "while")
                            && has_word(&stripped, "do")
                            && !has_word(&stripped, "end"))
                        || ((starts_with_keyword(trimmed, "do")
                            || trimmed
                                .strip_prefix("defer")
                                .is_some_and(|rest| starts_with_keyword(rest.trim_start(), "do")))
                            && !has_block_brace
                            && !has_word(&stripped, "end"))
                        || (starts_with_keyword(trimmed, "repeat")
                            && !has_block_brace
                            && !has_word(&stripped, "until"))
                        || ((starts_with_keyword(trimmed, "enum")
                            || trimmed.strip_prefix("export ").is_some_and(|rest| {
                                starts_with_keyword(rest.trim_start(), "enum")
                            }))
                            && !has_block_brace
                            && !has_word(&stripped, "end"));

                    if flags.opens_match_brace {
                        openers.pop();
                        for open in openers.drain(..) {
                            block_stack.push(delimiter_frame(open, false, false));
                        }
                        block_stack.push(BlockKind::Match {
                            has_case: false,
                            braced: true,
                        });
                        indent_level += 1;
                    } else if flags.opens_match_end {
                        for open in openers.drain(..) {
                            block_stack.push(delimiter_frame(open, false, false));
                        }
                        block_stack.push(BlockKind::Match {
                            has_case: false,
                            braced: false,
                        });
                        indent_level += 1;
                    } else if opens_normal_block {
                        block_stack.push(BlockKind::Normal);
                        indent_level += 1;
                    } else if opens_expr_if {
                        let if_pos = expr_if_pos.expect("opens_expr_if implies expr_if_pos");
                        let before_if = scan_delimiters(&stripped[..if_pos]).1;
                        let after_if = scan_delimiters(&stripped[if_pos + 2..]).1;
                        openers.clear();
                        let added = ifs.saturating_sub(elses).max(usize::from(bare_else));
                        if before_if.is_empty()
                            && let Some(BlockKind::ExprIf {
                                open,
                                awaiting_else,
                            }) = block_stack.last_mut()
                            && !*awaiting_else
                        {
                            *open += added;
                            *awaiting_else = bare_else;
                        } else {
                            for open in before_if {
                                block_stack.push(delimiter_frame(open, false, false));
                            }
                            block_stack.push(BlockKind::ExprIf {
                                open: added,
                                awaiting_else: bare_else,
                            });
                            indent_level += 1;
                        }
                        push_openers(
                            after_if,
                            flags.opens_brace_block,
                            has_block_brace,
                            &mut block_stack,
                            &mut indent_level,
                        );
                    }

                    push_openers(
                        openers,
                        flags.opens_brace_block,
                        has_block_brace,
                        &mut block_stack,
                        &mut indent_level,
                    );
                }
            }

            if !ends_with_expr_continuation(&stripped) {
                pop_finished_expr_ifs(&mut block_stack, &mut indent_level);
            }
        }
    }

    // Safety check: verify formatted output preserves identical tokens and valid syntax
    crate::compiler::parse(&out).map_err(|err| format!("formatting corrupted syntax: {}", err))?;

    let tokens_before: Vec<(&'static str, String)> = crate::lexer::Lexer::new(source)
        .tokenize()
        .map_err(|err| format!("cannot tokenize source: {}", err))?
        .into_iter()
        .map(|t| (t.kind, t.value))
        .collect();

    let tokens_after: Vec<(&'static str, String)> = crate::lexer::Lexer::new(&out)
        .tokenize()
        .map_err(|err| format!("formatting corrupted tokens: {}", err))?
        .into_iter()
        .map(|t| (t.kind, t.value))
        .collect();

    if tokens_before != tokens_after {
        return Err("formatting altered program tokens".to_string());
    }

    Ok(out)
}

fn find_unclosed_multiline(line: &str) -> Option<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '"' || chars[i] == '\'' {
            let quote = chars[i];
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                } else if chars[i] == quote {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if chars[i] == '-'
            && i + 1 < chars.len()
            && chars[i + 1] == '-'
            && !is_decrement_at(&chars, i)
        {
            let j = i + 2;
            if j < chars.len() && chars[j] == '[' {
                let eq_start = j + 1;
                let mut eq_end = eq_start;
                while eq_end < chars.len() && chars[eq_end] == '=' {
                    eq_end += 1;
                }
                if eq_end < chars.len() && chars[eq_end] == '[' {
                    let eq_count = eq_end - eq_start;
                    let closer = format!("]{}]", "=".repeat(eq_count));
                    let rest: String = chars[eq_end + 1..].iter().collect();
                    if let Some(pos) = rest.find(&closer) {
                        i = eq_end + 1 + pos + closer.len();
                        continue;
                    } else {
                        return Some(closer);
                    }
                }
            }
            return None;
        }
        if chars[i] == '[' && i + 1 < chars.len() {
            let eq_start = i + 1;
            let mut eq_end = eq_start;
            while eq_end < chars.len() && chars[eq_end] == '=' {
                eq_end += 1;
            }
            if eq_end < chars.len() && chars[eq_end] == '[' {
                let eq_count = eq_end - eq_start;
                let closer = format!("]{}]", "=".repeat(eq_count));
                let rest: String = chars[eq_end + 1..].iter().collect();
                if let Some(pos) = rest.find(&closer) {
                    i = eq_end + 1 + pos + closer.len();
                    continue;
                } else {
                    return Some(closer);
                }
            }
        }
        i += 1;
    }
    None
}

/// Whether the `--` at `chars[i]` is a decrement statement, not a comment.
fn is_decrement_at(chars: &[char], i: usize) -> bool {
    let before: String = chars[..i].iter().collect();
    let after: String = chars[i + 2..].iter().collect();
    crate::parser::tokenizer::CommentEngine::is_decrement_in(&before, &after)
}

fn strip_strings_and_comments(line: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '-'
            && i + 1 < chars.len()
            && chars[i + 1] == '-'
            && !is_decrement_at(&chars, i)
        {
            break;
        }
        if chars[i] == '"' || chars[i] == '\'' || chars[i] == '`' {
            let quote = chars[i];
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                } else if chars[i] == quote {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            // An empty string stands in for the literal, so a `{` after it
            // still reads as following a value.
            out.push_str("\"\"");
            continue;
        }
        if chars[i] == '[' && i + 1 < chars.len() {
            let mut j = i + 1;
            while j < chars.len() && chars[j] == '=' {
                j += 1;
            }
            if j < chars.len() && chars[j] == '[' {
                let eq_count = j - (i + 1);
                let closer = format!("]{}]", "=".repeat(eq_count));
                let rest: String = chars[j + 1..].iter().collect();
                if let Some(pos) = rest.find(&closer) {
                    i = j + 1 + pos + closer.len();
                    out.push_str("\"\"");
                    continue;
                } else {
                    break;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn has_word(s: &str, word: &str) -> bool {
    let bytes = s.as_bytes();
    let word_bytes = word.as_bytes();
    let mut pos = 0;
    while pos + word_bytes.len() <= bytes.len() {
        if let Some(idx) = s[pos..].find(word) {
            let start = pos + idx;
            let end = start + word_bytes.len();
            let before_ok = start == 0
                || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'_');
            let after_ok =
                end == bytes.len() || (!bytes[end].is_ascii_alphanumeric() && bytes[end] != b'_');
            if before_ok && after_ok {
                return true;
            }
            pos = start + 1;
        } else {
            break;
        }
    }
    false
}

fn normalize_line_spacing(line: &str) -> String {
    // If it's a comment, keep as is
    if line.starts_with("--") {
        return line.to_string();
    }
    line.to_string()
}

/// Formats a file or directory recursively.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    const USAGE: &str = "Usage: neyuki fmt [--check] [--block-style <then-end|braces>] <file|dir>";
    let mut check = false;
    let mut style_flag: Option<BlockStyle> = None;
    let mut targets: Vec<&String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--check" {
            check = true;
        } else if arg == "--block-style" {
            let value = iter
                .next()
                .ok_or_else(|| "--block-style needs a value".to_string())?;
            style_flag = Some(value.parse()?);
        } else if let Some(value) = arg.strip_prefix("--block-style=") {
            style_flag = Some(value.parse()?);
        } else if !arg.starts_with("--") {
            targets.push(arg);
        }
    }

    if targets.is_empty() {
        return Err(USAGE.to_string());
    }

    let mut unformatted_count = 0;
    let mut files = Vec::new();

    for target in targets {
        let p = Path::new(target);
        if p.is_file() {
            files.push(p.to_path_buf());
        } else if p.is_dir() {
            collect_nyk_files(p, &mut files);
        } else {
            return Err(format!("path '{}' does not exist", target));
        }
    }

    for file in files {
        let content = fs::read_to_string(&file)
            .map_err(|e| format!("failed to read {}: {}", file.display(), e))?;
        let style = match style_flag {
            Some(style) => style,
            None => manifest_block_style(&file)?,
        };
        match format_source_styled(&content, style) {
            Ok(formatted) => {
                if formatted != content {
                    unformatted_count += 1;
                    if check {
                        eprintln!("Diff in {}", file.display());
                    } else {
                        fs::write(&file, formatted)
                            .map_err(|e| format!("failed to write {}: {}", file.display(), e))?;
                        println!("Formatted {}", file.display());
                    }
                }
            }
            Err(e) => {
                eprintln!("Warning: skipping {}: {}", file.display(), e);
            }
        }
    }

    if check && unformatted_count > 0 {
        Err(format!(
            "{} file(s) need formatting. Run `neyuki fmt <path>` to fix.",
            unformatted_count
        ))
    } else {
        Ok(())
    }
}

fn collect_nyk_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_nyk_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "nyk") {
                out.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_source_preserves_valid_code() {
        let input = "local x = 1\nlocal y = 2\nreturn x + y\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(formatted, "local x = 1\nlocal y = 2\nreturn x + y\n");
    }

    #[test]
    fn test_format_source_keeps_destructuring_a_table_pattern() {
        let input = "local {\na,\nb as c = 1,\n} = t\nlocal { d: number } = u\nif x then\nlocal { e } = t\nprint(e)\nend\n";
        let expected = "local {\n    a,\n    b as c = 1,\n} = t\nlocal { d: number } = u\nif x then\n    local { e } = t\n    print(e)\nend\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), expected);
    }

    #[test]
    fn test_format_source_keeps_destructured_parameters_and_loop_names() {
        let input = "local function f({ a, b as c = 1 }, d)\nreturn a\nend\nlocal g = function({ z }) return z end\nfor _, { x, y } in ipairs(t) do\nprint(x)\nend\n";
        let expected = "local function f({ a, b as c = 1 }, d)\n    return a\nend\nlocal g = function({ z }) return z end\nfor _, { x, y } in ipairs(t) do\n    print(x)\nend\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), expected);
    }

    #[test]
    fn test_format_source_indents_functions() {
        let input = "function add(a, b)\nreturn a + b\nend\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(formatted, "function add(a, b)\n    return a + b\nend\n");
    }

    #[test]
    fn test_format_source_indents_local_functions_and_assigned_functions() {
        let input = "local function add(a, b)\nreturn a + b\nend\nlocal f = function(x)\nreturn x * 2\nend\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(
            formatted,
            "local function add(a, b)\n    return a + b\nend\nlocal f = function(x)\n    return x * 2\nend\n"
        );
    }

    #[test]
    fn test_format_source_keeps_names_without_initializers() {
        let input = "local a, b, c\nconst d, e\nprint(a)\n";
        assert_eq!(format_source(input).unwrap(), input);
    }

    #[test]
    fn test_format_source_preserves_multiline_raw_strings() {
        let input = "local s = [[\nfirst line\n    indented line\nlast line\n]]\nlocal x = 1\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(formatted, input);
    }

    #[test]
    fn test_format_source_ignores_braces_in_strings_and_comments() {
        let input = "local s = \"{foo}\"\n-- comment with {bar}\nlocal t = {\na = 1,\n}\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(
            formatted,
            "local s = \"{foo}\"\n-- comment with {bar}\nlocal t = {\n    a = 1,\n}\n"
        );
    }

    #[test]
    fn test_format_source_indents_brace_blocks() {
        let input = "local function abc(a) {\nif a > 1 {\nreturn a\n} elseif a == 1 {\nreturn 1\n} else {\nreturn 0\n}\n}\n";
        let expected = "local function abc(a) {\n    if a > 1 {\n        return a\n    } elseif a == 1 {\n        return 1\n    } else {\n        return 0\n    }\n}\n";
        assert_eq!(format_source(input).unwrap(), expected);
    }

    #[test]
    fn test_format_source_defer_in_both_styles() {
        let ends = "do\n    defer f(1)\n    defer do\n        g()\n    end\nend\n";
        let braces = "do {\n    defer f(1)\n    defer {\n        g()\n    }\n}\n";
        let messy = "do\ndefer f(1)\ndefer do\ng()\nend\nend\n";
        assert_eq!(format_source(messy).unwrap(), ends);
        let to = |src: &str, style| format_source_styled(src, style).unwrap();
        assert_eq!(to(ends, BlockStyle::Braces), braces);
        assert_eq!(to(braces, BlockStyle::ThenEnd), ends);
        assert_eq!(to(braces, BlockStyle::Braces), braces);
    }

    #[test]
    fn test_format_source_indents_brace_loops_match_and_enum() {
        let input = "for i = 1, 3 {\nprint(i)\n}\nwhile x {\nx = false\n}\ndo {\nlocal y = 1\n}\nrepeat {\nn = n + 1\n} until n > 3\nenum Color {\nRed,\nGreen,\n}\nmatch c {\ncase 1:\nprint(\"one\")\ndefault:\nprint(\"other\")\n}\nlocal t = options ?? {\na = 1,\n}\n";
        let expected = "for i = 1, 3 {\n    print(i)\n}\nwhile x {\n    x = false\n}\ndo {\n    local y = 1\n}\nrepeat {\n    n = n + 1\n} until n > 3\nenum Color {\n    Red,\n    Green,\n}\nmatch c {\n    case 1:\n        print(\"one\")\n    default:\n        print(\"other\")\n}\nlocal t = options ?? {\n    a = 1,\n}\n";
        assert_eq!(format_source(input).unwrap(), expected);
    }

    #[test]
    fn test_format_source_indents_struct_fields_and_table_calls() {
        let input = "struct Vector {\nx: number,\ny: number = 0,\nlabel: string?,\n}\nexport struct P { a: number }\nfunction Vector:length()\nreturn 1\nend\nlocal v = Vector {\nx = 1,\n}\nlocal w = Vector { x = 1 }\nif w.x == 1 {\nprint(w)\n}\nlocal struct = {\na = 1,\n}\nif struct {\nprint(struct)\n}\n";
        let expected = "struct Vector {\n    x: number,\n    y: number = 0,\n    label: string?,\n}\nexport struct P { a: number }\nfunction Vector:length()\n    return 1\nend\nlocal v = Vector {\n    x = 1,\n}\nlocal w = Vector { x = 1 }\nif w.x == 1 {\n    print(w)\n}\nlocal struct = {\n    a = 1,\n}\nif struct {\n    print(struct)\n}\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), expected);
    }

    #[test]
    fn test_format_source_brace_headers_and_callbacks() {
        let input = "if a and\nb {\nprint(a)\n}\nfoo(function() {\nprint(1)\n})\nif x == \"y\" { print(x) }\nwhile x do local s = `{x}`\nprint(s)\nend\n";
        let expected = "if a and\n    b {\n    print(a)\n}\nfoo(function() {\n    print(1)\n})\nif x == \"y\" { print(x) }\nwhile x do local s = `{x}`\n    print(s)\nend\n";
        assert_eq!(format_source(input).unwrap(), expected);
    }

    #[test]
    fn test_format_source_match_case_no_staircase() {
        let input = "match c\ncase 1:\nname = \"one\"\ncase 2:\nname = \"two\"\ndefault:\nname = \"other\"\nend\nlocal done = true\n";
        let formatted = format_source(input).unwrap();
        let expected = "match c\n    case 1:\n        name = \"one\"\n    case 2:\n        name = \"two\"\n    default:\n        name = \"other\"\nend\nlocal done = true\n";
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_format_source_idempotent() {
        let input = "local x = 10\nif x > 5 then\n    print(x)\nend\n";
        let formatted1 = format_source(input).unwrap();
        let formatted2 = format_source(&formatted1).unwrap();
        assert_eq!(formatted1, formatted2);
    }

    #[test]
    fn test_format_source_identifiers_with_keyword_prefixes() {
        let input = "function test()\nendpoint = 1\nending = 2\nelsewhere = 3\nuntil_done = 4\nreturn endpoint\nend\n";
        let formatted = format_source(input).unwrap();
        let expected = "function test()\n    endpoint = 1\n    ending = 2\n    elsewhere = 3\n    until_done = 4\n    return endpoint\nend\n";
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_format_source_local_match_and_assignment_not_block() {
        let input =
            "function test()\nlocal match = \"regex\"\nmatch = \"updated\"\nreturn match\nend\n";
        let formatted = format_source(input).unwrap();
        let expected = "function test()\n    local match = \"regex\"\n    match = \"updated\"\n    return match\nend\n";
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_format_source_multiline_comments_midline_and_level_matching() {
        let input = "local x = 1 --[[\n    first comment line\n    second comment line\n]]\nlocal y = 2 --[==[\n    comment with ]] inside\n]==]\nlocal z = 3\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(formatted, input);
    }

    #[test]
    fn test_format_source_multiline_if_header() {
        let input = "if cond1\nand cond2 then\nprint(\"ok\")\nend\n";
        let formatted = format_source(input).unwrap();
        let expected = "if cond1\n    and cond2 then\n    print(\"ok\")\nend\n";
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_format_source_multiline_for_header() {
        let input = "for k, v in\npairs(t) do\nprint(k, v)\nend\n";
        let formatted = format_source(input).unwrap();
        let expected = "for k, v in\n    pairs(t) do\n    print(k, v)\nend\n";
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_format_source_multiline_parens() {
        let input = "local res = call(\narg1,\narg2\n)\n";
        let formatted = format_source(input).unwrap();
        let expected = "local res = call(\n    arg1,\n    arg2\n)\n";
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_format_source_multiline_function_params() {
        // Parameters sit one level in; `): T` lines up with the header.
        let input = "local function f(\na,\nb\n): number\nreturn a + b\nend\nlocal x = 1\n";
        let formatted = format_source(input).unwrap();
        let expected =
            "local function f(\n    a,\n    b\n): number\n    return a + b\nend\nlocal x = 1\n";
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), formatted);

        // An inline callback with its parameters on their own lines.
        let input = "pcall(function(\nx\n)\nprint(x)\nend)\nlocal y = 2\n";
        let formatted = format_source(input).unwrap();
        let expected = "pcall(function(\n    x\n)\n    print(x)\nend)\nlocal y = 2\n";
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn test_format_source_multiline_function_params_brace_body() {
        let input = "function g(\na\n) {\nprint(a)\n}\nlocal z = 3\n";
        let formatted = format_source(input).unwrap();
        let expected = "function g(\n    a\n) {\n    print(a)\n}\nlocal z = 3\n";
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn test_format_source_table_as_last_call_argument() {
        let input = "local t = {}\ntable.insert(t, {\na = 1,\n})\nreturn t\n";
        let formatted = format_source(input).unwrap();
        let expected = "local t = {}\ntable.insert(t, {\n    a = 1,\n})\nreturn t\n";
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), formatted);

        // Closers on separate lines, and nested tables inside a call.
        let input = "f({\na = 1,\n}\n)\nlocal x = g({{\nb = 2,\n}, {\nc = 3,\n}})\nreturn x\n";
        let formatted = format_source(input).unwrap();
        let expected =
            "f({\n    a = 1,\n}\n)\nlocal x = g({{\n    b = 2,\n}, {\n    c = 3,\n}})\nreturn x\n";
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_format_source_callback_followed_by_statements() {
        let input = "foo(function()\nprint(\"inside\")\nend)\nlocal after = 1\n";
        let formatted = format_source(input).unwrap();
        let expected = "foo(function()\n    print(\"inside\")\nend)\nlocal after = 1\n";
        assert_eq!(formatted, expected);

        let round_trip = format_source(&formatted).unwrap();
        assert_eq!(round_trip, formatted);
    }

    #[test]
    fn test_format_source_callback_in_table() {
        let input = "local t = {\nf = function()\nreturn 1\nend,\n}\nlocal after = 2\n";
        let formatted = format_source(input).unwrap();
        let expected =
            "local t = {\n    f = function()\n        return 1\n    end,\n}\nlocal after = 2\n";
        assert_eq!(formatted, expected);

        let round_trip = format_source(&formatted).unwrap();
        assert_eq!(round_trip, formatted);
    }

    #[test]
    fn test_format_source_pcall_callback() {
        let input = "pcall(function()\nerror(\"err\")\nend)\nlocal after = 3\n";
        let formatted = format_source(input).unwrap();
        let expected = "pcall(function()\n    error(\"err\")\nend)\nlocal after = 3\n";
        assert_eq!(formatted, expected);

        let round_trip = format_source(&formatted).unwrap();
        assert_eq!(round_trip, formatted);
    }

    #[test]
    fn test_format_source_match_inside_function() {
        let input = "function test(x)\nmatch x\ncase 1:\nreturn \"one\"\ncase 2:\nreturn \"two\"\ndefault:\nreturn \"other\"\nend\nend\n";
        let formatted = format_source(input).unwrap();
        let expected = "function test(x)\n    match x\n        case 1:\n            return \"one\"\n        case 2:\n            return \"two\"\n        default:\n            return \"other\"\n    end\nend\n";
        assert_eq!(formatted, expected);

        let round_trip = format_source(&formatted).unwrap();
        assert_eq!(round_trip, formatted);
    }

    #[test]
    fn test_format_source_repeat_until_multiline_condition() {
        let input = "repeat\nwork()\nuntil (\ncond1\nand cond2\n)\n";
        let formatted = format_source(input).unwrap();
        let expected = "repeat\n    work()\nuntil (\n    cond1\n    and cond2\n)\n";
        assert_eq!(formatted, expected);

        let round_trip = format_source(&formatted).unwrap();
        assert_eq!(round_trip, formatted);
    }

    #[test]
    fn test_format_source_else_elseif_in_block() {
        let input = "function test()\nif a then\nb()\nelseif c then\nd()\nelse\ne()\nend\nend\n";
        let formatted = format_source(input).unwrap();
        let expected = "function test()\n    if a then\n        b()\n    elseif c then\n        d()\n    else\n        e()\n    end\nend\n";
        assert_eq!(formatted, expected);

        let round_trip = format_source(&formatted).unwrap();
        assert_eq!(round_trip, formatted);
    }

    #[test]
    fn test_format_source_multiline_elseif_header() {
        let input = "function test()\nif a then\nb()\nelseif c\nand d then\ne()\nend\nend\n";
        let formatted = format_source(input).unwrap();
        let expected = "function test()\n    if a then\n        b()\n    elseif c\n        and d then\n        e()\n    end\nend\n";
        assert_eq!(formatted, expected);

        let round_trip = format_source(&formatted).unwrap();
        assert_eq!(round_trip, formatted);
    }

    #[test]
    fn test_format_source_crlf_preservation() {
        let input = "local x = 1\r\nif x then\r\nprint(x)\r\nend\r\n";
        let formatted = format_source(input).unwrap();
        let expected = "local x = 1\r\nif x then\r\n    print(x)\r\nend\r\n";
        assert_eq!(formatted, expected);
        assert!(formatted.contains("\r\n"));

        let round_trip = format_source(&formatted).unwrap();
        assert_eq!(round_trip, formatted);
    }

    #[test]
    fn test_format_source_idempotency_all_files() {
        let mut files = Vec::new();
        collect_nyk_files(Path::new("tests"), &mut files);
        collect_nyk_files(Path::new("examples"), &mut files);

        assert!(
            !files.is_empty(),
            "Should find .nyk files in tests and examples"
        );

        for file in files {
            let content = match fs::read_to_string(&file) {
                Ok(c) => c,
                Err(_) => continue,
            };

            if let Ok(first_format) = format_source(&content) {
                let second_format = format_source(&first_format).unwrap_or_else(|err| {
                    panic!("Second format failed on {}: {}", file.display(), err)
                });
                assert_eq!(
                    first_format,
                    second_format,
                    "Formatting is not idempotent for file {}",
                    file.display()
                );
            }
        }
    }

    #[test]
    fn test_format_source_type_declarations() {
        let src = "export type Options = { name: string?, frame: ((events: {any}, dt: number) -> ())? }\ntype Point = {\n        x: number,\n  y: number,\n    }\nlocal p: Point = { x = 1, y = 2 }\nif true then\ntype Inner = number\nend\n";
        let formatted = format_source(src).unwrap();
        assert_eq!(
            formatted,
            "export type Options = { name: string?, frame: ((events: {any}, dt: number) -> ())? }\ntype Point = {\n    x: number,\n    y: number,\n}\nlocal p: Point = { x = 1, y = 2 }\nif true then\n    type Inner = number\nend\n"
        );
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    const THEN_END: &str = "local function clamp(n, lo, hi)\n    if n < lo then\n        return lo\n    elseif n > hi then\n        return hi\n    else\n        return n\n    end\nend\n";
    const BRACES: &str = "local function clamp(n, lo, hi) {\n    if n < lo {\n        return lo\n    } elseif n > hi {\n        return hi\n    } else {\n        return n\n    }\n}\n";

    #[test]
    fn test_block_style_then_end_to_braces_and_back() {
        let braced = format_source_styled(THEN_END, BlockStyle::Braces).unwrap();
        assert_eq!(braced, BRACES);
        let back = format_source_styled(&braced, BlockStyle::ThenEnd).unwrap();
        assert_eq!(back, THEN_END);
    }

    #[test]
    fn test_block_style_is_idempotent() {
        for style in [BlockStyle::Braces, BlockStyle::ThenEnd] {
            let once = format_source_styled(THEN_END, style).unwrap();
            assert_eq!(format_source_styled(&once, style).unwrap(), once);
        }
    }

    #[test]
    fn test_block_style_one_liners() {
        let src = "for i = 1, 10 do print(i) end\nwhile x do x = f(x) end\nlocal f = function(a) return a end\ndo local t = {} end\nrepeat n = n - 1 until n == 0\nif a then b() else c() end\n";
        let braced = format_source_styled(src, BlockStyle::Braces).unwrap();
        assert_eq!(
            braced,
            "for i = 1, 10 { print(i) }\nwhile x { x = f(x) }\nlocal f = function(a) { return a }\ndo { local t = {} }\nrepeat { n = n - 1 } until n == 0\nif a { b() } else { c() }\n"
        );
        let back = format_source_styled(&braced, BlockStyle::ThenEnd).unwrap();
        assert_eq!(back, src);
    }

    #[test]
    fn test_block_style_after_a_postfix_question_mark() {
        let src = "local function f(r)\n    if r? then return 1 end\n    while g(r)? do h() end\n    for _, x in r? do h(x?) end\n    return if r? then (r?).a else r? ?? 1\nend\n";
        let braced = format_source_styled(src, BlockStyle::Braces).unwrap();
        assert_eq!(
            braced,
            "local function f(r) {\n    if r? { return 1 }\n    while g(r)? { h() }\n    for _, x in r? { h(x?) }\n    return if r? then (r?).a else r? ?? 1\n}\n"
        );
        assert_eq!(
            format_source_styled(&braced, BlockStyle::ThenEnd).unwrap(),
            src
        );
        assert_eq!(format_source(src).unwrap(), src);
    }

    #[test]
    fn test_format_source_indents_blocks_after_a_postfix_question_mark() {
        let input =
            "local function f(r)\nif r? then\nlocal v = {\na = r?,\nb = r?.b,\n}\nend\nend\n";
        let expected = "local function f(r)\n    if r? then\n        local v = {\n            a = r?,\n            b = r?.b,\n        }\n    end\nend\n";
        assert_eq!(format_source(input).unwrap(), expected);
    }

    #[test]
    fn test_block_style_else_if_chain() {
        let braced = "if a {\n    x()\n} else if b {\n    y()\n} else {\n        z()\n}\n";
        let plain = format_source_styled(braced, BlockStyle::ThenEnd).unwrap();
        assert_eq!(
            plain,
            "if a then\n    x()\nelseif b then\n    y()\nelse\n    z()\nend\n"
        );
        let again = format_source_styled(&plain, BlockStyle::Braces).unwrap();
        assert_eq!(
            again,
            "if a {\n    x()\n} elseif b {\n    y()\n} else {\n    z()\n}\n"
        );
    }

    #[test]
    fn test_block_style_repeat_and_methods() {
        let src = "repeat\n    line = next()\nuntil line == nil\nfunction Account:deposit(n)\n    self.total = self.total + n\nend\n";
        let braced = format_source_styled(src, BlockStyle::Braces).unwrap();
        assert_eq!(
            braced,
            "repeat {\n    line = next()\n} until line == nil\nfunction Account:deposit(n) {\n    self.total = self.total + n\n}\n"
        );
        assert_eq!(
            format_source_styled(&braced, BlockStyle::ThenEnd).unwrap(),
            src
        );
    }

    #[test]
    fn test_block_style_keeps_comments_strings_and_blank_lines() {
        let src = "-- if x then end\nlocal s = \"do end { }\" -- while true do\nlocal l = [[\nif a then\nend\n]]\n\nif s == nil then -- check\n    print(`end then {s} do`)\nend -- done\n";
        let braced = format_source_styled(src, BlockStyle::Braces).unwrap();
        assert_eq!(
            braced,
            "-- if x then end\nlocal s = \"do end { }\" -- while true do\nlocal l = [[\nif a then\nend\n]]\n\nif s == nil { -- check\n    print(`end then {s} do`)\n} -- done\n"
        );
        assert_eq!(
            format_source_styled(&braced, BlockStyle::ThenEnd).unwrap(),
            src
        );
    }

    #[test]
    fn test_block_style_leaves_match_enum_and_tables_alone() {
        let src = "enum Shape { Circle(r), Square(s) }\nlocal t = { a = 1, b = { 2 } }\nmatch t {\n    case 1: print(1)\n    default: print(2)\n}\n";
        for style in [BlockStyle::Braces, BlockStyle::ThenEnd] {
            assert_eq!(format_source_styled(src, style).unwrap(), src);
        }
    }

    #[test]
    fn test_or_range_and_struct_patterns_keep_their_form() {
        let src = "struct P { x, y }\nmatch v {\n    case 1 | 2:\n        print(1)\n    case -3..-1:\n        print(2)\n    case P { x, y = 1..2 | 5, .. }:\n        print(x)\n    default:\n        print(0)\n}\n";
        for style in [BlockStyle::Braces, BlockStyle::ThenEnd] {
            assert_eq!(format_source_styled(src, style).unwrap(), src);
        }
    }

    #[test]
    fn test_block_style_mixed_nesting() {
        let src = "local function f(xs) {\n    for i, x in xs do\n        if x then\n            print(x)\n        end\n    end\n}\n";
        let plain = format_source_styled(src, BlockStyle::ThenEnd).unwrap();
        assert_eq!(
            plain,
            "local function f(xs)\n    for i, x in xs do\n        if x then\n            print(x)\n        end\n    end\nend\n"
        );
        let braced = format_source_styled(src, BlockStyle::Braces).unwrap();
        assert_eq!(
            braced,
            "local function f(xs) {\n    for i, x in xs {\n        if x {\n            print(x)\n        }\n    }\n}\n"
        );
    }

    #[test]
    fn test_block_style_over_the_test_corpus() {
        let mut files = Vec::new();
        collect_nyk_files(Path::new("tests"), &mut files);
        collect_nyk_files(Path::new("examples"), &mut files);
        collect_nyk_files(Path::new("bootstrap"), &mut files);
        for file in files {
            let Ok(content) = fs::read_to_string(&file) else {
                continue;
            };
            if format_source(&content).is_err() {
                continue;
            }
            for style in [BlockStyle::Braces, BlockStyle::ThenEnd] {
                let once = format_source_styled(&content, style).unwrap_or_else(|err| {
                    panic!("{} in {} failed: {}", style.as_str(), file.display(), err)
                });
                crate::compiler::parse(&once).unwrap_or_else(|err| {
                    panic!(
                        "{} output of {} is invalid: {}",
                        style.as_str(),
                        file.display(),
                        err
                    )
                });
                let twice = format_source_styled(&once, style).unwrap();
                assert_eq!(
                    once,
                    twice,
                    "{} is not idempotent for {}",
                    style.as_str(),
                    file.display()
                );
            }
        }
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("neyuki-fmt-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        dir
    }

    #[test]
    fn test_block_style_manifest_setting_and_flag() {
        let dir = scratch_dir("manifest");
        fs::write(
            dir.join("neyuki.toml"),
            "[package]\nname = \"demo\"\n\n[fmt]\nblock_style = \"braces\"\n",
        )
        .unwrap();
        let file = dir.join("src").join("a.nyk");
        fs::write(&file, THEN_END).unwrap();
        assert_eq!(manifest_block_style(&file).unwrap(), BlockStyle::Braces);

        let path = file.to_string_lossy().to_string();
        run_cli(std::slice::from_ref(&path)).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), BRACES);

        run_cli(&[
            "--block-style".to_string(),
            "then-end".to_string(),
            path.clone(),
        ])
        .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), THEN_END);

        run_cli(&["--block-style=braces".to_string(), path]).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), BRACES);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_block_style_manifest_default_and_errors() {
        let dir = scratch_dir("default");
        let file = dir.join("src").join("a.nyk");
        fs::write(&file, BRACES).unwrap();
        // No manifest above the file (the scratch dir sits in the temp dir).
        if manifest_block_style(&file).is_ok_and(|s| s == BlockStyle::ThenEnd) {
            run_cli(&[file.to_string_lossy().to_string()]).unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), THEN_END);
        }

        fs::write(dir.join("neyuki.toml"), "[fmt]\nblock_style = \"curly\"\n").unwrap();
        let err = manifest_block_style(&file).unwrap_err();
        assert!(err.contains("curly"), "{}", err);
        let err = run_cli(&["--block-style", "curly", "x.nyk"].map(String::from)).unwrap_err();
        assert!(err.contains("curly"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_format_source_if_expressions_are_not_blocks() {
        let src = "local x = if a then 1 else 2\nprint(x)\nlocal y = if a then 1\nelseif b then 2\nelse 3\nprint(y)\nfunction f()\nreturn if a then 1 else 2\nend\nprint(`{if a then 1 else 2}`)\n";
        let formatted = format_source(src).unwrap();
        let expected = "local x = if a then 1 else 2\nprint(x)\nlocal y = if a then 1\n    elseif b then 2\n    else 3\nprint(y)\nfunction f()\n    return if a then 1 else 2\nend\nprint(`{if a then 1 else 2}`)\n";
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn test_format_source_keeps_optional_chains() {
        let src = "local a = user?.name\nlocal b = user?.[k]?.x\nlocal c = user?:greet(1)\n";
        assert_eq!(format_source(src).unwrap(), src);
    }

    #[test]
    fn test_format_source_match_expressions() {
        let src = "function area(s)\nlocal a = match s {\ncase 1: 10\ncase 2: if s then 1 else 2\ndefault: 0\n}\nlocal b = match s\ncase 1: 10\ndefault: 0\nend\nreturn a + b\nend\n";
        let formatted = format_source(src).unwrap();
        let expected = "function area(s)\n    local a = match s {\n        case 1: 10\n        case 2: if s then 1 else 2\n        default: 0\n    }\n    local b = match s\n        case 1: 10\n        default: 0\n    end\n    return a + b\nend\n";
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn test_block_style_leaves_if_and_match_expressions_alone() {
        let src = "local x = if a then 1 else 2\nlocal y = match x { case 1: 10, default: 0 }\nif x then\n    print(if y then x else y)\nend\n";
        let braced = format_source_styled(src, BlockStyle::Braces).unwrap();
        assert_eq!(
            braced,
            "local x = if a then 1 else 2\nlocal y = match x { case 1: 10, default: 0 }\nif x {\n    print(if y then x else y)\n}\n"
        );
        assert_eq!(
            format_source_styled(&braced, BlockStyle::ThenEnd).unwrap(),
            src
        );
    }

    #[test]
    fn test_format_source_struct_literals_in_blocks_and_conditions() {
        let src = "function f()\nlocal v = Vector { x = 1 }\nif check(Vector { x = 1 }) then\nprint(v)\nelseif check(Vector { x = 2 }) then\nprint(2)\nend\nend\nlocal after = 1\n";
        let expected = "function f()\n    local v = Vector { x = 1 }\n    if check(Vector { x = 1 }) then\n        print(v)\n    elseif check(Vector { x = 2 }) then\n        print(2)\n    end\nend\nlocal after = 1\n";
        let formatted = format_source(src).unwrap();
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), expected);

        let inline_fn = "function f() local v = Vector { x = 1 }\nprint(v)\nend\nlocal after = 2\n";
        let expected_inline =
            "function f() local v = Vector { x = 1 }\n    print(v)\nend\nlocal after = 2\n";
        let formatted_inline = format_source(inline_fn).unwrap();
        assert_eq!(formatted_inline, expected_inline);
        assert_eq!(format_source(&formatted_inline).unwrap(), expected_inline);
    }

    #[test]
    fn test_format_source_multiline_if_expr_no_indent_leak() {
        let src = "local y = if a then\n1\nelse\n2\nlocal z = 3\nfunction f(a)\nreturn if a then\nVector {\nx = 1,\n}\nelse\nVector {\nx = 2,\n}\nend\nlocal done = 4\n";
        let expected = "local y = if a then\n    1\n    else\n    2\nlocal z = 3\nfunction f(a)\n    return if a then\n        Vector {\n            x = 1,\n        }\n        else\n        Vector {\n            x = 2,\n        }\nend\nlocal done = 4\n";
        let formatted = format_source(src).unwrap();
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), expected);
    }

    #[test]
    fn test_format_source_multiline_match_expr_cases() {
        let src = "function describe(v)\nlocal s = match v {\ncase 1:\n\"one\"\ndefault:\n\"other\"\n}\nreturn s\nend\n";
        let expected = "function describe(v)\n    local s = match v {\n        case 1:\n            \"one\"\n        default:\n            \"other\"\n    }\n    return s\nend\n";
        let formatted = format_source(src).unwrap();
        assert_eq!(formatted, expected);
        assert_eq!(format_source(&formatted).unwrap(), expected);
    }

    #[test]
    fn test_block_style_elseif_table_call_preserved_safely() {
        let src = "function demo()\nif a then\nx()\nelseif f { x = 1 } then\ny()\nend\nend\n";
        let expected_then_end = "function demo()\n    if a then\n        x()\n    elseif f { x = 1 } then\n        y()\n    end\nend\n";
        assert_eq!(
            format_source_styled(src, BlockStyle::ThenEnd).unwrap(),
            expected_then_end
        );
        // The enclosing function still converts to braces while the `if` with a
        // header-level table call in `elseif` keeps `then-end` so `{ x = 1 }`
        // is never misparsed as the `elseif` body.
        let expected_braces = "function demo() {\n    if a then\n        x()\n    elseif f { x = 1 } then\n        y()\n    end\n}\n";
        let braced = format_source_styled(src, BlockStyle::Braces).unwrap();
        assert_eq!(braced, expected_braces);
        assert_eq!(
            format_source_styled(&braced, BlockStyle::Braces).unwrap(),
            expected_braces
        );
        assert_eq!(
            format_source_styled(&braced, BlockStyle::ThenEnd).unwrap(),
            expected_then_end
        );

        // Inside parentheses, `f { x = 1 }` IS valid in a braced `elseif`.
        let enclosed = "if a then\n    x()\nelseif check(f { x = 1 }) then\n    y()\nend\n";
        let enclosed_braced = "if a {\n    x()\n} elseif check(f { x = 1 }) {\n    y()\n}\n";
        assert_eq!(
            format_source_styled(enclosed, BlockStyle::Braces).unwrap(),
            enclosed_braced
        );
        assert_eq!(
            format_source_styled(enclosed_braced, BlockStyle::ThenEnd).unwrap(),
            enclosed
        );
    }
}
