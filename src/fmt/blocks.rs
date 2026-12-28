//! Block style normalisation for `neyuki fmt`.
//!
//! The parser records where every block's delimiters sit in the token stream
//! (see `parser::BlockMark`). This pass turns those marks into text edits
//! that swap `then`/`do` ... `end` for `{ ... }` or back, leaving everything
//! else (comments, strings, blank lines, tables, `match`, `enum`) untouched.
//!
//! A mark is skipped when one of its tokens can't be located exactly in the
//! source, and the whole conversion is dropped when the result does not parse
//! to the same blocks and the same remaining tokens, so a conversion never
//! changes what a program means.

use crate::lexer::Token;
use crate::parser::{BlockMark, block_marks};
use crate::pkg::manifest::BlockStyle;

struct Edit {
    start: usize,
    end: usize,
    text: String,
}

struct Ctx<'a> {
    source: &'a str,
    tokens: &'a [Token],
    line_starts: Vec<usize>,
}

impl Ctx<'_> {
    /// The byte range of token `i`, when the source holds its text there.
    fn span(&self, i: usize) -> Option<(usize, usize)> {
        let tok = self.tokens.get(i)?;
        if !matches!(tok.kind, "keyword" | "symbol" | "name" | "number") {
            return None;
        }
        let line_start = *self.line_starts.get(tok.line.checked_sub(1)?)?;
        let (offset, _) = self.source[line_start..]
            .char_indices()
            .nth(tok.col.checked_sub(1)?)?;
        let start = line_start + offset;
        let end = start + tok.value.len();
        (self.source.get(start..end)? == tok.value).then_some((start, end))
    }

    fn value(&self, i: usize) -> &str {
        self.tokens.get(i).map_or("", |t| t.value.as_str())
    }

    /// Replaces a delimiter by punctuation (`{`, `}`, `} else {`...).
    fn replace(&self, i: usize, text: &str, edits: &mut Vec<Edit>) -> Option<()> {
        let (start, end) = self.span(i)?;
        edits.push(Edit {
            start,
            end,
            text: text.to_string(),
        });
        Some(())
    }

    /// Replaces a delimiter by a keyword, spaced from what touches it.
    fn replace_word(&self, i: usize, word: &str, edits: &mut Vec<Edit>) -> Option<()> {
        let (start, end) = self.span(i)?;
        let lead = self.source[..start]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace());
        let trail = self.source[end..]
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace());
        edits.push(Edit {
            start,
            end,
            text: format!(
                "{}{}{}",
                if lead { " " } else { "" },
                word,
                if trail { " " } else { "" }
            ),
        });
        Some(())
    }

    fn insert_after(&self, i: usize, text: &str, edits: &mut Vec<Edit>) -> Option<()> {
        let (_, end) = self.span(i)?;
        edits.push(Edit {
            start: end,
            end,
            text: text.to_string(),
        });
        Some(())
    }

    fn insert_before(&self, i: usize, text: &str, edits: &mut Vec<Edit>) -> Option<()> {
        let (start, _) = self.span(i)?;
        edits.push(Edit {
            start,
            end: start,
            text: text.to_string(),
        });
        Some(())
    }

    /// Removes a delimiter along with the space that separated it, or its
    /// whole line when it is the only thing there.
    fn delete(&self, i: usize, edits: &mut Vec<Edit>) -> Option<()> {
        let (start, end) = self.span(i)?;
        let line_start = self.source[..start].rfind('\n').map_or(0, |at| at + 1);
        let line_end = self.source[end..]
            .find('\n')
            .map_or(self.source.len(), |at| end + at);
        let before = &self.source[line_start..start];
        let after = &self.source[end..line_end];
        if before.trim().is_empty() && after.trim().is_empty() {
            let stop = (line_end + 1).min(self.source.len());
            edits.push(Edit {
                start: line_start,
                end: stop,
                text: String::new(),
            });
            return Some(());
        }
        let spaced = after.is_empty() || after.starts_with(char::is_whitespace);
        let trimmed = before.trim_end_matches([' ', '\t']);
        let from = if spaced {
            line_start + trimmed.len()
        } else {
            start
        };
        edits.push(Edit {
            start: from,
            end,
            text: String::new(),
        });
        Some(())
    }

    /// Whether any `elseif` condition of an unbraced `if` contains a table
    /// call (`f { ... }`) at header level that a braced `elseif` would parse
    /// as the branch body instead of part of the condition.
    fn elseif_has_header_table_call(&self, opens: &[usize], joints: &[usize]) -> bool {
        let mut open_idx = 1;
        for &joint in joints {
            if self.value(joint) != "elseif" {
                continue;
            }
            let Some(&then_at) = opens.get(open_idx) else {
                return true;
            };
            open_idx += 1;
            let cond_tokens = self.tokens.get(joint + 1..then_at).unwrap_or(&[]);
            if !cond_tokens
                .iter()
                .any(|t| t.kind == "symbol" && t.value == "{")
            {
                continue;
            }
            let Some((_, cond_start)) = self.span(joint) else {
                return true;
            };
            let Some((cond_end, _)) = self.span(then_at) else {
                return true;
            };
            let Some(cond_src) = self.source.get(cond_start..cond_end) else {
                return true;
            };
            if !crate::parser::header_expr_consumes_all(cond_src) {
                return true;
            }
        }
        false
    }

    fn mark_edits(&self, mark: &BlockMark, braces: bool) -> Option<Vec<Edit>> {
        let mut edits = Vec::new();
        match mark {
            BlockMark::Body {
                braced,
                has_keyword,
                open,
                close,
            } => {
                if *braced == braces {
                    return Some(edits);
                }
                if braces {
                    if *has_keyword {
                        self.replace(*open, "{", &mut edits)?;
                    } else {
                        self.insert_after(open.checked_sub(1)?, " {", &mut edits)?;
                    }
                    self.replace(*close, "}", &mut edits)?;
                } else {
                    if *has_keyword {
                        self.replace_word(*open, "do", &mut edits)?;
                    } else {
                        self.delete(*open, &mut edits)?;
                    }
                    self.replace_word(*close, "end", &mut edits)?;
                }
            }
            BlockMark::Repeat {
                braced,
                open,
                close,
            } => {
                if *braced == braces {
                    return Some(edits);
                }
                if braces {
                    self.insert_after(*open, " {", &mut edits)?;
                    self.insert_before(*close, "} ", &mut edits)?;
                } else {
                    self.delete(*open, &mut edits)?;
                    self.delete(*close, &mut edits)?;
                }
            }
            BlockMark::If {
                braced,
                opens,
                closes,
                joints,
                end,
                else_if,
            } => {
                if *braced == braces {
                    return Some(edits);
                }
                if braces {
                    if self.elseif_has_header_table_call(opens, joints) {
                        return None;
                    }
                    for &open in opens {
                        self.replace(open, "{", &mut edits)?;
                    }
                    for &joint in joints {
                        let text = if self.value(joint) == "elseif" {
                            "} elseif"
                        } else {
                            "} else {"
                        };
                        self.replace(joint, text, &mut edits)?;
                    }
                    self.replace((*end)?, "}", &mut edits)?;
                } else {
                    for &close in closes {
                        if joints.contains(&(close + 1)) {
                            self.delete(close, &mut edits)?;
                        } else {
                            self.replace_word(close, "end", &mut edits)?;
                        }
                    }
                    for &open in opens {
                        if joints.contains(&open.checked_sub(1)?) {
                            self.delete(open, &mut edits)?;
                        } else {
                            self.replace_word(open, "then", &mut edits)?;
                        }
                    }
                    if let Some(if_at) = else_if {
                        let else_at = if_at.checked_sub(1)?;
                        self.replace(else_at, "elseif", &mut edits)?;
                        self.delete(*if_at, &mut edits)?;
                    }
                }
            }
        }
        Some(edits)
    }
}

/// Whether a token is one the conversion may add, drop or change.
fn is_structural(tok: &Token) -> bool {
    matches!(tok.kind, "keyword" | "symbol")
        && matches!(
            tok.value.as_str(),
            "{" | "}" | "then" | "do" | "end" | "else" | "elseif" | "if" | "until" | "repeat"
        )
}

/// What a run of marks adds up to. Block bodies are compared one by one; `if`
/// chains by the conditions and `else`s they hold in all, because a braced
/// `else if` and an `elseif` read as one chain after conversion.
#[derive(Debug, Default, PartialEq, Eq)]
struct Summary {
    bodies: Vec<(u8, bool)>,
    conds: usize,
    elses: usize,
}

impl Summary {
    fn add(&mut self, mark: &BlockMark, tokens: &[Token], braced: bool) {
        match mark {
            BlockMark::Body { .. } => self.bodies.push((0, braced)),
            BlockMark::Repeat { .. } => self.bodies.push((1, braced)),
            BlockMark::If { joints, .. } => {
                let is = |at: &usize, word: &str| tokens.get(*at).is_some_and(|t| t.value == word);
                self.conds += 1 + joints.iter().filter(|j| is(j, "elseif")).count();
                self.elses += joints.iter().filter(|j| is(j, "else")).count();
            }
        }
    }
}

fn is_braced(mark: &BlockMark) -> bool {
    match mark {
        BlockMark::Body { braced, .. }
        | BlockMark::Repeat { braced, .. }
        | BlockMark::If { braced, .. } => *braced,
    }
}

fn convert(source: &str, style: BlockStyle) -> Option<String> {
    let braces = style == BlockStyle::Braces;
    let (tokens, marks) = block_marks(source).ok()?;
    let mut line_starts = vec![0];
    line_starts.extend(source.match_indices('\n').map(|(at, _)| at + 1));
    let ctx = Ctx {
        source,
        tokens: &tokens,
        line_starts,
    };

    let mut edits: Vec<Edit> = Vec::new();
    let mut expected = Summary::default();
    let mut skipped = false;
    let mut joined = 0;
    for mark in &marks {
        let mut braced = is_braced(mark);
        match ctx.mark_edits(mark, braces) {
            Some(found) => {
                if braced != braces
                    && let BlockMark::If {
                        else_if: Some(_), ..
                    } = mark
                {
                    // `else if` becomes `elseif`: the two chains join.
                    joined += 1;
                }
                braced = braces;
                edits.extend(found);
            }
            None => skipped = true,
        }
        expected.add(mark, &tokens, braced);
    }
    if edits.is_empty() {
        return Some(source.to_string());
    }

    edits.sort_by_key(|e| (e.start, e.end));
    if edits.windows(2).any(|w| w[1].start < w[0].end) {
        return None;
    }
    let mut out = String::with_capacity(source.len() + 16);
    let mut at = 0;
    for edit in &edits {
        out.push_str(&source[at..edit.start]);
        out.push_str(&edit.text);
        at = edit.end;
    }
    out.push_str(&source[at..]);

    // The result must hold the same blocks, in the style asked for, around
    // the same other tokens.
    let (new_tokens, new_marks) = block_marks(&out).ok()?;
    let mut found = Summary::default();
    for mark in &new_marks {
        found.add(mark, &new_tokens, is_braced(mark));
    }
    if !skipped && new_marks.iter().any(|m| is_braced(m) != braces) {
        return None;
    }
    let rest = |toks: &[Token]| -> Vec<(&'static str, String)> {
        toks.iter()
            .filter(|t| !is_structural(t))
            .map(|t| (t.kind, t.value.clone()))
            .collect()
    };
    (found.elses + joined == expected.elses
        && found.conds == expected.conds
        && found.bodies == expected.bodies
        && rest(&tokens) == rest(&new_tokens))
    .then_some(out)
}

/// Rewrites every block of `source` in `style`. When a block can't be
/// converted safely the source comes back as it was.
pub fn convert_blocks(source: &str, style: BlockStyle) -> String {
    convert(source, style).unwrap_or_else(|| source.to_string())
}
