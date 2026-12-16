//! Line reading for the REPL, including unfinished multi-line chunks.

#[derive(Clone, Debug, Default)]
pub struct LineHistory {
    entries: Vec<String>,
    cursor: usize,
    max_entries: usize,
}

impl LineHistory {
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: Vec::new(),
            cursor: 0,
            max_entries: if max_entries == 0 { 100 } else { max_entries },
        }
    }

    pub fn add(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.entries.last().map(|s| s.as_str()) == Some(trimmed) {
            return;
        }
        if self.entries.len() >= self.max_entries {
            self.entries.remove(0);
        }
        self.entries.push(trimmed.to_string());
        self.cursor = self.entries.len();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChunkStatus {
    Complete,
    Incomplete { depth: usize, reason: &'static str },
    Empty,
}

#[derive(Clone, Debug)]
pub struct ReadLineEngine {
    buffer: String,
    history: LineHistory,
    prompt: &'static str,
    continuation_prompt: &'static str,
}

impl Default for ReadLineEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadLineEngine {
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
            history: LineHistory::new(200),
            prompt: "> ",
            continuation_prompt: ">> ",
        }
    }

    pub fn prompt(&self) -> &'static str {
        if self.is_continuation() {
            self.continuation_prompt
        } else {
            self.prompt
        }
    }

    pub fn is_continuation(&self) -> bool {
        !self.buffer.is_empty()
    }

    pub fn feed_line(&mut self, line: &str) -> ChunkStatus {
        if self.buffer.is_empty() && line.trim().is_empty() {
            return ChunkStatus::Empty;
        }

        self.buffer.push_str(line);
        let status = self.analyze_buffer();
        if matches!(status, ChunkStatus::Complete) {
            self.history.add(&self.buffer);
        }
        status
    }

    pub fn take_chunk(&mut self) -> String {
        std::mem::take(&mut self.buffer)
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
    }

    pub fn current_buffer(&self) -> &str {
        &self.buffer
    }

    pub fn history(&self) -> &LineHistory {
        &self.history
    }

    /// Analyzes the accumulated buffer to check if it has complete constructs
    /// or needs continuation.
    pub fn analyze_buffer(&self) -> ChunkStatus {
        let src = self.buffer.trim();
        if src.is_empty() {
            return ChunkStatus::Empty;
        }

        let mut block_depth: isize = 0;
        let mut paren_depth: isize = 0;
        let mut bracket_depth: isize = 0;
        let mut brace_depth: isize = 0;
        let mut in_single_quote = false;
        let mut in_double_quote = false;
        let mut in_backtick = false;

        let mut chars = src.chars().peekable();
        let mut word = String::new();
        // The last word or symbol seen, to tell a `{` that opens a block
        // (`if x {`, `function f() {`) from one that opens a table.
        let mut prev = String::new();
        // Brace depths of `function`s still waiting for a body: a block `{`
        // there replaces the `end` the keyword was counted for.
        let mut fn_bodies: Vec<isize> = Vec::new();
        // Brace depth of an `elseif` waiting for its `then` or `{`: a `then`
        // there continues the open `if` instead of starting a new block.
        let mut elseif_depth: Option<isize> = None;
        let mut prev_char: Option<char> = None;
        let mut prev_non_ws: Option<char> = None;
        let mut word_after_member = false;

        while let Some(ch) = chars.next() {
            if in_single_quote {
                if ch == '\\' {
                    let _ = chars.next();
                } else if ch == '\'' {
                    in_single_quote = false;
                    prev = "'".to_string();
                }
                prev_char = Some(ch);
                if !ch.is_whitespace() {
                    prev_non_ws = Some(ch);
                }
                continue;
            }
            if in_double_quote {
                if ch == '\\' {
                    let _ = chars.next();
                } else if ch == '"' {
                    in_double_quote = false;
                    prev = "\"".to_string();
                }
                prev_char = Some(ch);
                if !ch.is_whitespace() {
                    prev_non_ws = Some(ch);
                }
                continue;
            }
            if in_backtick {
                if ch == '\\' {
                    let _ = chars.next();
                } else if ch == '`' {
                    in_backtick = false;
                    prev = "`".to_string();
                }
                prev_char = Some(ch);
                if !ch.is_whitespace() {
                    prev_non_ws = Some(ch);
                }
                continue;
            }

            // Line comment `--` (only when preceded by start-of-input or whitespace,
            // matching CommentEngine so postfix `x--` is not mistaken for a comment).
            if ch == '-'
                && chars.peek() == Some(&'-')
                && prev_char.is_none_or(|p| p.is_whitespace())
            {
                chars.next();
                // skip till newline
                for c in chars.by_ref() {
                    if c == '\n' {
                        prev_char = Some('\n');
                        break;
                    }
                }
                word.clear();
                continue;
            }

            match ch {
                '\'' => in_single_quote = true,
                '"' => in_double_quote = true,
                '`' => in_backtick = true,
                '(' => paren_depth += 1,
                ')' => paren_depth = (paren_depth - 1).max(0),
                '[' => bracket_depth += 1,
                ']' => bracket_depth = (bracket_depth - 1).max(0),
                '{' => {
                    if opens_block(&prev) {
                        if elseif_depth == Some(brace_depth) {
                            elseif_depth = None;
                        }
                        if fn_bodies.last() == Some(&brace_depth) {
                            fn_bodies.pop();
                            block_depth = (block_depth - 1).max(0);
                        } else if prev == "do" {
                            block_depth = (block_depth - 1).max(0);
                        }
                    }
                    brace_depth += 1;
                }
                '}' => brace_depth = (brace_depth - 1).max(0),
                c if c.is_ascii_alphanumeric() || c == '_' => {
                    if word.is_empty() {
                        word_after_member = matches!(prev_non_ws, Some('.' | ':'));
                    }
                    word.push(c);
                    // check next char
                    if chars
                        .peek()
                        .is_none_or(|next| !next.is_ascii_alphanumeric() && *next != '_')
                    {
                        if !word_after_member {
                            match word.as_str() {
                                "function" => {
                                    block_depth += 1;
                                    fn_bodies.push(brace_depth);
                                }
                                "then" => {
                                    if elseif_depth == Some(brace_depth) {
                                        elseif_depth = None;
                                    } else {
                                        block_depth += 1;
                                    }
                                }
                                "do" | "repeat" => {
                                    block_depth += 1;
                                }
                                "elseif" => {
                                    elseif_depth = Some(brace_depth);
                                }
                                "end" | "until" => {
                                    block_depth = (block_depth - 1).max(0);
                                }
                                _ => {}
                            }
                            // A statement keyword means the function header is over.
                            if is_statement_keyword(&word) {
                                fn_bodies.clear();
                            }
                        }
                        prev = std::mem::take(&mut word);
                        word_after_member = false;
                    }
                }
                _ => {
                    word.clear();
                    word_after_member = false;
                }
            }
            if !ch.is_whitespace() && !ch.is_ascii_alphanumeric() && ch != '_' {
                prev = joined_symbol(&prev, ch);
            }
            prev_char = Some(ch);
            if !ch.is_whitespace() {
                prev_non_ws = Some(ch);
            }
        }

        if in_single_quote || in_double_quote {
            return ChunkStatus::Incomplete {
                depth: 1,
                reason: "Unterminated string literal",
            };
        }
        if in_backtick {
            return ChunkStatus::Incomplete {
                depth: 1,
                reason: "Unterminated template literal",
            };
        }
        if paren_depth > 0 || bracket_depth > 0 || brace_depth > 0 {
            let total = (paren_depth + bracket_depth + brace_depth) as usize;
            return ChunkStatus::Incomplete {
                depth: total,
                reason: "Unclosed delimiter",
            };
        }
        if block_depth > 0 {
            return ChunkStatus::Incomplete {
                depth: block_depth as usize,
                reason: "Unclosed block (expected 'end' or 'until')",
            };
        }

        ChunkStatus::Complete
    }
}

/// The previous token after the symbol `ch`: `ch` itself, or `->` / `??`
/// when it completes one.
pub(crate) fn joined_symbol(prev: &str, ch: char) -> String {
    match (prev, ch) {
        ("-", '>') => "->".to_string(),
        ("?", '?') => "??".to_string(),
        _ => ch.to_string(),
    }
}

/// Whether a `{` right after the token `prev` (a word, or a symbol as
/// `joined_symbol` builds it) opens a block rather than a table. A table
/// never follows the end of an expression or type, while a block body does:
/// `if x {`, `function f(): T? {`, `} else {`, `do {`.
pub(crate) fn opens_block(prev: &str) -> bool {
    match prev {
        ")" | "]" | "}" | "\"" | "'" | "`" | "?" | ">" => true,
        "return" | "and" | "or" | "not" | "in" | "until" | "then" | "local" | "const"
        | "global" => false,
        _ => prev.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'),
    }
}

fn is_statement_keyword(word: &str) -> bool {
    matches!(
        word,
        "local"
            | "const"
            | "global"
            | "return"
            | "if"
            | "while"
            | "for"
            | "repeat"
            | "do"
            | "then"
            | "break"
            | "continue"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_readline_complete_and_empty() {
        let mut engine = ReadLineEngine::new();
        assert_eq!(engine.prompt(), "> ");
        assert_eq!(engine.feed_line(""), ChunkStatus::Empty);
        assert_eq!(engine.feed_line("   \n"), ChunkStatus::Empty);

        let status = engine.feed_line("local x = 10\n");
        assert_eq!(status, ChunkStatus::Complete);
        assert_eq!(engine.take_chunk(), "local x = 10\n");
    }

    #[test]
    fn test_readline_multiline_blocks() {
        let mut engine = ReadLineEngine::new();
        let s1 = engine.feed_line("function calculate(a, b)\n");
        assert!(matches!(s1, ChunkStatus::Incomplete { .. }));
        assert!(engine.is_continuation());
        assert_eq!(engine.prompt(), ">> ");

        let s2 = engine.feed_line("    return a + b\n");
        assert!(matches!(s2, ChunkStatus::Incomplete { .. }));

        let s3 = engine.feed_line("end\n");
        assert_eq!(s3, ChunkStatus::Complete);
        assert_eq!(
            engine.take_chunk(),
            "function calculate(a, b)\n    return a + b\nend\n"
        );
    }

    #[test]
    fn test_readline_brace_blocks() {
        let mut engine = ReadLineEngine::new();
        assert!(matches!(
            engine.feed_line("local function add(a, b) {\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("    if a > b { return a }\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("}\n"), ChunkStatus::Complete);
        engine.take_chunk();

        for chunk in [
            "do {\n}\n",
            "while x {\n}\n",
            "repeat {\n} until x\n",
            "local f = function(): number { return 1 }\n",
            "function f() local t = {} end\n",
            "if x == \"a\" {\n} else {\n}\n",
        ] {
            let mut engine = ReadLineEngine::new();
            let mut status = ChunkStatus::Empty;
            for line in chunk.split_inclusive('\n') {
                status = engine.feed_line(line);
            }
            assert_eq!(status, ChunkStatus::Complete, "{chunk:?}");
        }
    }

    #[test]
    fn test_readline_unclosed_delimiters() {
        let mut engine = ReadLineEngine::new();
        let s1 = engine.feed_line("local list = [1, 2, \n");
        assert!(matches!(s1, ChunkStatus::Incomplete { .. }));

        let s2 = engine.feed_line("3]\n");
        assert_eq!(s2, ChunkStatus::Complete);
    }

    #[test]
    fn test_readline_history() {
        let mut engine = ReadLineEngine::new();
        engine.feed_line("print(1)\n");
        engine.take_chunk();
        engine.feed_line("print(2)\n");
        engine.take_chunk();

        assert_eq!(engine.history().len(), 2);
        assert_eq!(engine.history().entries()[0], "print(1)");
        assert_eq!(engine.history().entries()[1], "print(2)");
    }

    #[test]
    fn test_readline_elseif_member_and_decrement() {
        let mut engine = ReadLineEngine::new();
        assert!(matches!(
            engine.feed_line("if a then\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("elseif b then\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("end\n"), ChunkStatus::Complete);
        let _ = engine.take_chunk();

        assert_eq!(
            engine.feed_line("local v = t.then\n"),
            ChunkStatus::Complete
        );
        let _ = engine.take_chunk();

        assert!(matches!(
            engine.feed_line("x--; if y then\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("end\n"), ChunkStatus::Complete);
    }
}
