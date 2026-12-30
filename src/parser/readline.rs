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

        let chars: Vec<char> = src.chars().collect();
        let mut scanner = Scanner::new();
        let mut in_single_quote = false;
        let mut in_double_quote = false;
        let mut in_backtick = false;
        let mut word = String::new();
        let mut prev_char: Option<char> = None;
        let mut prev_non_ws: Option<char> = None;
        let mut word_after_member = false;

        let mut i = 0;
        while i < chars.len() {
            let ch = chars[i];
            i += 1;

            if in_single_quote {
                if ch == '\\' {
                    i += 1;
                } else if ch == '\'' {
                    in_single_quote = false;
                    scanner.prev = "'".to_string();
                }
                prev_char = Some(ch);
                if !ch.is_whitespace() {
                    prev_non_ws = Some(ch);
                }
                continue;
            }
            if in_double_quote {
                if ch == '\\' {
                    i += 1;
                } else if ch == '"' {
                    in_double_quote = false;
                    scanner.prev = "\"".to_string();
                }
                prev_char = Some(ch);
                if !ch.is_whitespace() {
                    prev_non_ws = Some(ch);
                }
                continue;
            }
            if in_backtick {
                if ch == '\\' {
                    i += 1;
                } else if ch == '`' {
                    in_backtick = false;
                    scanner.prev = "`".to_string();
                }
                prev_char = Some(ch);
                if !ch.is_whitespace() {
                    prev_non_ws = Some(ch);
                }
                continue;
            }

            // Line or long-bracket comment `--` / `--[=[ ... ]=]` (only when
            // preceded by start-of-input or whitespace, matching CommentEngine
            // so postfix `x--` is not mistaken for a comment).
            if ch == '-'
                && chars.get(i) == Some(&'-')
                && prev_char.is_none_or(|p| p.is_whitespace())
            {
                i += 1;
                let comment_start = if chars.get(i) == Some(&'-') && chars.get(i + 1) != Some(&'-')
                {
                    i + 1
                } else {
                    i
                };
                if let Some((level, body_start)) = long_bracket_open(&chars, comment_start) {
                    let Some((after_close, saw_newline)) =
                        find_long_bracket_close(&chars, body_start, level)
                    else {
                        return ChunkStatus::Incomplete {
                            depth: 1,
                            reason: "Unterminated block comment",
                        };
                    };
                    i = after_close;
                    if saw_newline {
                        scanner.on_newline();
                    }
                    prev_char = Some(' ');
                    word.clear();
                    word_after_member = false;
                    continue;
                }
                while i < chars.len() {
                    let c = chars[i];
                    i += 1;
                    if c == '\n' {
                        prev_char = Some('\n');
                        scanner.on_newline();
                        break;
                    }
                }
                word.clear();
                word_after_member = false;
                continue;
            }

            match ch {
                '\n' => {
                    word.clear();
                    word_after_member = false;
                    scanner.on_newline();
                }
                '\'' => {
                    scanner.on_quote();
                    in_single_quote = true;
                }
                '"' => {
                    scanner.on_quote();
                    in_double_quote = true;
                }
                '`' => {
                    scanner.on_quote();
                    in_backtick = true;
                }
                '(' => scanner.on_open_paren(),
                ')' => scanner.on_close_paren(),
                '[' => {
                    if let Some((level, body_start)) = long_bracket_open(&chars, i - 1) {
                        word.clear();
                        word_after_member = false;
                        scanner.on_quote();
                        let Some((after_close, _)) =
                            find_long_bracket_close(&chars, body_start, level)
                        else {
                            return ChunkStatus::Incomplete {
                                depth: 1,
                                reason: "Unterminated string literal",
                            };
                        };
                        i = after_close;
                        scanner.prev = "\"".to_string();
                        prev_char = Some(']');
                        prev_non_ws = Some(']');
                        continue;
                    }
                    scanner.on_open_bracket();
                }
                ']' => scanner.on_close_bracket(),
                '{' => scanner.on_open_brace(),
                '}' => scanner.on_close_brace(),
                ':' => scanner.on_colon(&chars, i),
                c if c.is_ascii_alphanumeric() || c == '_' => {
                    if word.is_empty() {
                        word_after_member = matches!(prev_non_ws, Some('.' | ':'));
                    }
                    word.push(c);
                    if chars
                        .get(i)
                        .is_none_or(|next| !next.is_ascii_alphanumeric() && *next != '_')
                    {
                        let w = std::mem::take(&mut word);
                        scanner.on_word(&w, word_after_member, &chars, i);
                        scanner.prev = w;
                        word_after_member = false;
                    }
                }
                c if c.is_whitespace() => {
                    word.clear();
                    word_after_member = false;
                }
                other => {
                    word.clear();
                    word_after_member = false;
                    scanner.on_symbol(other);
                }
            }
            if !ch.is_whitespace() && !ch.is_ascii_alphanumeric() && ch != '_' {
                scanner.prev = joined_symbol(&scanner.prev, ch);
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
        if scanner.depths.paren > 0 || scanner.depths.bracket > 0 || scanner.depths.brace > 0 {
            let total =
                (scanner.depths.paren + scanner.depths.bracket + scanner.depths.brace) as usize;
            return ChunkStatus::Incomplete {
                depth: total,
                reason: "Unclosed delimiter",
            };
        }

        let mut unclosed_blocks = 0usize;
        let mut unclosed_expr_ifs = 0usize;
        for block in &scanner.blocks {
            match block {
                OpenBlock::End
                | OpenBlock::IfThen
                | OpenBlock::Repeat
                | OpenBlock::MatchEnd { .. } => unclosed_blocks += 1,
                OpenBlock::ExprIf { phase, .. } if *phase != ExprIfPhase::ElseExpr => {
                    unclosed_expr_ifs += 1;
                }
                _ => {}
            }
        }
        if unclosed_blocks > 0 {
            return ChunkStatus::Incomplete {
                depth: unclosed_blocks,
                reason: "Unclosed block (expected 'end' or 'until')",
            };
        }
        if unclosed_expr_ifs > 0 {
            return ChunkStatus::Incomplete {
                depth: unclosed_expr_ifs,
                reason: "Incomplete if-expression (expected 'else')",
            };
        }
        if !scanner.headers.is_empty() {
            return ChunkStatus::Incomplete {
                depth: scanner.headers.len(),
                reason: "Incomplete block header",
            };
        }

        ChunkStatus::Complete
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Depths {
    paren: isize,
    bracket: isize,
    brace: isize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExprIfPhase {
    Cond,
    Then,
    ElseStart,
    ElseExpr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenBlock {
    End,
    IfThen,
    IfBrace { brace_depth: isize },
    Repeat,
    MatchBrace { brace_depth: isize, is_expr: bool },
    MatchEnd { is_expr: bool },
    BraceBlock { brace_depth: isize },
    TableBrace { brace_depth: isize },
    ExprIf { depths: Depths, phase: ExprIfPhase },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForStage {
    Vars,
    NumericStart,
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FnStage {
    BeforeParams,
    InParams,
    AfterParams,
    ReturnType { complete: bool },
    AfterReturnType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Header {
    If { depths: Depths },
    ElseIfThen { depths: Depths },
    ElseIfBrace { depths: Depths },
    ElseBrace { depths: Depths },
    While { depths: Depths },
    For { depths: Depths, stage: ForStage },
    Do { depths: Depths },
    Repeat { depths: Depths },
    Match { depths: Depths, is_expr: bool },
    Enum { depths: Depths, named: bool },
    Function { depths: Depths, stage: FnStage },
    CaseHead { depths: Depths, in_guard: bool },
}

struct Scanner {
    depths: Depths,
    blocks: Vec<OpenBlock>,
    headers: Vec<Header>,
    prev: String,
    just_closed_if_brace: Option<Depths>,
    after_case_colon: bool,
}

impl Scanner {
    fn new() -> Self {
        Self {
            depths: Depths::default(),
            blocks: Vec::new(),
            headers: Vec::new(),
            prev: String::new(),
            just_closed_if_brace: None,
            after_case_colon: false,
        }
    }

    fn pop_completed_expr_ifs(&mut self) {
        while matches!(
            self.blocks.last(),
            Some(OpenBlock::ExprIf {
                depths,
                phase: ExprIfPhase::ElseExpr,
            }) if *depths == self.depths
        ) {
            self.blocks.pop();
        }
    }

    fn note_expr_if_value(&mut self) {
        if let Some(OpenBlock::ExprIf { depths, phase }) = self.blocks.last_mut()
            && *depths == self.depths
            && *phase == ExprIfPhase::ElseStart
        {
            *phase = ExprIfPhase::ElseExpr;
        }
    }

    fn note_expr_if_continuation(&mut self) {
        if let Some(OpenBlock::ExprIf { depths, phase }) = self.blocks.last_mut()
            && *depths == self.depths
            && *phase == ExprIfPhase::ElseExpr
        {
            *phase = ExprIfPhase::ElseStart;
        }
    }

    fn on_newline(&mut self) {
        if let Some(Header::Function { depths, stage }) = self.headers.last_mut()
            && *depths == self.depths
            && matches!(stage, FnStage::ReturnType { complete: true })
        {
            *stage = FnStage::AfterReturnType;
        }
    }

    fn finish_non_brace_headers(&mut self) {
        if matches!(
            self.headers.last(),
            Some(
                Header::Do { depths }
                    | Header::Repeat { depths }
                    | Header::ElseBrace { depths }
                    | Header::Function {
                        depths,
                        stage: FnStage::AfterParams | FnStage::AfterReturnType,
                    }
            ) if *depths == self.depths
        ) {
            self.headers.pop();
        }
    }

    fn is_expr_position(&self) -> bool {
        if matches!(
            self.headers.last(),
            Some(Header::ElseBrace { depths }) if *depths == self.depths
        ) {
            return false;
        }
        if self.after_case_colon {
            for block in self.blocks.iter().rev() {
                match block {
                    OpenBlock::MatchBrace { is_expr, .. } | OpenBlock::MatchEnd { is_expr } => {
                        return *is_expr;
                    }
                    _ => {}
                }
            }
            return false;
        }
        if let Some(OpenBlock::ExprIf { depths, phase }) = self.blocks.last()
            && *depths == self.depths
        {
            match phase {
                ExprIfPhase::ElseStart => return true,
                ExprIfPhase::Then if self.prev == "then" => return true,
                ExprIfPhase::Cond if matches!(self.prev.as_str(), "if" | "elseif") => {
                    return true;
                }
                _ => {}
            }
        }
        match self.prev.as_str() {
            "=" | "==" | "!=" | "~=" | "<" | ">" | "<=" | ">=" | "+" | "-" | "*" | "/" | "//"
            | "%" | "^" | "&" | "|" | "~" | ".." | "??" | "#" | "(" | "[" | "," | "return"
            | "and" | "or" | "not" | "until" | "in" => true,
            "{" | ";" => matches!(self.blocks.last(), Some(OpenBlock::TableBrace { .. })),
            "if" | "elseif" | "while" => matches!(
                self.headers.last(),
                Some(
                    Header::If { depths }
                        | Header::ElseIfThen { depths }
                        | Header::ElseIfBrace { depths }
                        | Header::While { depths }
                ) if *depths == self.depths
            ),
            _ => false,
        }
    }

    fn in_match_body(&self) -> bool {
        for block in self.blocks.iter().rev() {
            match block {
                OpenBlock::ExprIf {
                    depths,
                    phase: ExprIfPhase::ElseExpr,
                } if *depths == self.depths => continue,
                OpenBlock::MatchBrace { brace_depth, .. } => {
                    return self.depths.brace == *brace_depth + 1;
                }
                OpenBlock::MatchEnd { .. } => return true,
                _ => return false,
            }
        }
        false
    }

    fn on_quote(&mut self) {
        self.just_closed_if_brace = None;
        self.after_case_colon = false;
        self.finish_non_brace_headers();
        if matches!(
            self.headers.last(),
            Some(Header::Function {
                depths,
                stage: FnStage::ReturnType { .. },
            }) if *depths == self.depths
        ) {
            self.headers.pop();
        }
        self.note_expr_if_value();
    }

    fn on_open_paren(&mut self) {
        self.just_closed_if_brace = None;
        self.after_case_colon = false;
        if let Some(Header::Function { depths, stage }) = self.headers.last_mut()
            && *depths == self.depths
        {
            match stage {
                FnStage::BeforeParams => *stage = FnStage::InParams,
                FnStage::ReturnType { complete: false } => {}
                _ => {
                    self.headers.pop();
                }
            }
        } else {
            self.finish_non_brace_headers();
        }
        self.note_expr_if_value();
        self.depths.paren += 1;
    }

    fn on_close_paren(&mut self) {
        self.pop_completed_expr_ifs();
        self.just_closed_if_brace = None;
        self.after_case_colon = false;
        self.depths.paren = (self.depths.paren - 1).max(0);
        if let Some(Header::Function { depths, stage }) = self.headers.last_mut()
            && *depths == self.depths
        {
            match stage {
                FnStage::InParams => *stage = FnStage::AfterParams,
                FnStage::ReturnType { .. } => *stage = FnStage::ReturnType { complete: true },
                _ => {}
            }
        }
    }

    fn on_open_bracket(&mut self) {
        self.just_closed_if_brace = None;
        self.after_case_colon = false;
        if matches!(
            self.headers.last(),
            Some(Header::Function {
                depths,
                stage: FnStage::ReturnType { complete: false },
            }) if *depths == self.depths
        ) {
            // Array/tuple type `[T]` inside return type.
        } else if matches!(
            self.headers.last(),
            Some(Header::Function { depths, .. }) if *depths == self.depths
        ) {
            self.headers.pop();
        } else {
            self.finish_non_brace_headers();
        }
        self.note_expr_if_value();
        self.depths.bracket += 1;
    }

    fn on_close_bracket(&mut self) {
        self.pop_completed_expr_ifs();
        self.just_closed_if_brace = None;
        self.after_case_colon = false;
        self.depths.bracket = (self.depths.bracket - 1).max(0);
        if let Some(Header::Function { depths, stage }) = self.headers.last_mut()
            && *depths == self.depths
            && matches!(stage, FnStage::ReturnType { .. })
        {
            *stage = FnStage::ReturnType { complete: true };
        }
    }

    fn on_open_brace(&mut self) {
        self.just_closed_if_brace = None;
        self.after_case_colon = false;
        let brace_depth = self.depths.brace;

        if let Some(&header) = self.headers.last() {
            match header {
                Header::Function { depths, stage } if depths == self.depths => match stage {
                    FnStage::AfterParams
                    | FnStage::AfterReturnType
                    | FnStage::ReturnType { complete: true } => {
                        self.headers.pop();
                        if matches!(self.blocks.last(), Some(OpenBlock::End)) {
                            self.blocks.pop();
                        }
                        self.blocks.push(OpenBlock::BraceBlock { brace_depth });
                        self.depths.brace += 1;
                        return;
                    }
                    FnStage::BeforeParams
                        if self.prev != "function" && can_precede_block_brace(&self.prev) =>
                    {
                        self.headers.pop();
                        if matches!(self.blocks.last(), Some(OpenBlock::End)) {
                            self.blocks.pop();
                        }
                        self.blocks.push(OpenBlock::BraceBlock { brace_depth });
                        self.depths.brace += 1;
                        return;
                    }
                    FnStage::ReturnType { complete: false } => {
                        self.blocks.push(OpenBlock::TableBrace { brace_depth });
                        self.depths.brace += 1;
                        return;
                    }
                    _ => {}
                },
                Header::Do { depths } if depths == self.depths => {
                    self.headers.pop();
                    if matches!(self.blocks.last(), Some(OpenBlock::End)) {
                        self.blocks.pop();
                    }
                    self.blocks.push(OpenBlock::BraceBlock { brace_depth });
                    self.depths.brace += 1;
                    return;
                }
                Header::Repeat { depths } if depths == self.depths => {
                    self.headers.pop();
                    self.blocks.push(OpenBlock::BraceBlock { brace_depth });
                    self.depths.brace += 1;
                    return;
                }
                Header::ElseBrace { depths } if depths == self.depths => {
                    self.headers.pop();
                    self.blocks.push(OpenBlock::BraceBlock { brace_depth });
                    self.depths.brace += 1;
                    return;
                }
                Header::Enum {
                    depths,
                    named: true,
                } if depths == self.depths => {
                    self.headers.pop();
                    self.blocks.push(OpenBlock::BraceBlock { brace_depth });
                    self.depths.brace += 1;
                    return;
                }
                Header::If { depths } | Header::ElseIfBrace { depths }
                    if depths == self.depths && can_precede_block_brace(&self.prev) =>
                {
                    self.headers.pop();
                    self.blocks.push(OpenBlock::IfBrace { brace_depth });
                    self.depths.brace += 1;
                    return;
                }
                Header::While { depths }
                    if depths == self.depths && can_precede_block_brace(&self.prev) =>
                {
                    self.headers.pop();
                    self.blocks.push(OpenBlock::BraceBlock { brace_depth });
                    self.depths.brace += 1;
                    return;
                }
                Header::For {
                    depths,
                    stage: ForStage::Ready,
                } if depths == self.depths && can_precede_block_brace(&self.prev) => {
                    self.headers.pop();
                    self.blocks.push(OpenBlock::BraceBlock { brace_depth });
                    self.depths.brace += 1;
                    return;
                }
                Header::Match { depths, is_expr }
                    if depths == self.depths && can_precede_block_brace(&self.prev) =>
                {
                    self.headers.pop();
                    self.blocks.push(OpenBlock::MatchBrace {
                        brace_depth,
                        is_expr,
                    });
                    self.depths.brace += 1;
                    return;
                }
                _ => {}
            }
        }

        if self.prev == "defer" {
            self.blocks.push(OpenBlock::BraceBlock { brace_depth });
            self.depths.brace += 1;
            return;
        }

        // Not in a block header: this `{` opens a table, struct literal /
        // table-call (`Vector { x = 1 }`), destructuring pattern, or type.
        self.note_expr_if_value();
        self.blocks.push(OpenBlock::TableBrace { brace_depth });
        self.depths.brace += 1;
    }

    fn on_close_brace(&mut self) {
        self.pop_completed_expr_ifs();
        self.just_closed_if_brace = None;
        self.after_case_colon = false;
        self.depths.brace = (self.depths.brace - 1).max(0);
        match self.blocks.last().copied() {
            Some(OpenBlock::IfBrace { brace_depth }) if brace_depth == self.depths.brace => {
                self.blocks.pop();
                self.just_closed_if_brace = Some(self.depths);
            }
            Some(
                OpenBlock::MatchBrace { brace_depth, .. }
                | OpenBlock::BraceBlock { brace_depth }
                | OpenBlock::TableBrace { brace_depth },
            ) if brace_depth == self.depths.brace => {
                self.blocks.pop();
            }
            _ => {}
        }
        if let Some(Header::Function { depths, stage }) = self.headers.last_mut()
            && *depths == self.depths
            && matches!(stage, FnStage::ReturnType { .. })
        {
            *stage = FnStage::ReturnType { complete: true };
        }
    }

    fn on_colon(&mut self, chars: &[char], next_idx: usize) {
        self.just_closed_if_brace = None;
        if let Some(Header::Function { depths, stage }) = self.headers.last_mut()
            && *depths == self.depths
        {
            match stage {
                FnStage::AfterParams => {
                    *stage = FnStage::ReturnType { complete: false };
                    return;
                }
                FnStage::BeforeParams => {
                    if !looks_like_method_call(chars, next_idx) {
                        *stage = FnStage::ReturnType { complete: false };
                    }
                    return;
                }
                _ => {}
            }
        }
        if let Some(Header::CaseHead { depths, in_guard }) = self.headers.last().copied()
            && depths == self.depths
            && (!in_guard || !is_guard_method_call(chars, next_idx))
        {
            self.headers.pop();
            self.after_case_colon = true;
        }
    }

    fn on_symbol(&mut self, ch: char) {
        self.just_closed_if_brace = None;
        self.after_case_colon = false;
        if let Some(Header::Function { depths, stage }) = self.headers.last_mut()
            && *depths == self.depths
        {
            match stage {
                FnStage::BeforeParams if ch == '.' => return,
                FnStage::ReturnType { complete } => match ch {
                    '|' | '.' | '<' | '-' => {
                        *complete = false;
                        return;
                    }
                    '?' => {
                        *complete = true;
                        return;
                    }
                    '>' => {
                        *complete = self.prev != "-";
                        return;
                    }
                    _ => {
                        self.headers.pop();
                    }
                },
                FnStage::AfterParams | FnStage::AfterReturnType => {
                    self.headers.pop();
                }
                _ => {}
            }
        } else {
            self.finish_non_brace_headers();
        }

        match ch {
            ';' => {
                self.pop_completed_expr_ifs();
            }
            ',' => {
                self.pop_completed_expr_ifs();
                if let Some(Header::For { depths, stage }) = self.headers.last_mut()
                    && *depths == self.depths
                    && *stage == ForStage::NumericStart
                {
                    *stage = ForStage::Ready;
                }
            }
            '=' => {
                if let Some(Header::For { depths, stage }) = self.headers.last_mut()
                    && *depths == self.depths
                    && *stage == ForStage::Vars
                {
                    *stage = ForStage::NumericStart;
                }
                if matches!(self.prev.as_str(), "=" | "!" | "~" | "<" | ">") {
                    self.note_expr_if_continuation();
                }
            }
            '.' => {
                if self.prev == ".." {
                    self.note_expr_if_value();
                } else if self.prev == "." {
                    self.note_expr_if_continuation();
                }
            }
            '?' => {
                if self.prev == "?" {
                    self.note_expr_if_continuation();
                }
            }
            '+' | '*' | '/' | '%' | '^' | '&' | '|' | '<' | '>' => {
                self.note_expr_if_continuation();
            }
            '-' if self.prev != "-" => {
                self.note_expr_if_continuation();
            }
            _ => {}
        }
    }

    fn on_word(&mut self, word: &str, word_after_member: bool, chars: &[char], next_idx: usize) {
        if word_after_member {
            if let Some(Header::Function {
                depths,
                stage: FnStage::ReturnType { complete },
            }) = self.headers.last_mut()
                && *depths == self.depths
                && !*complete
                && !is_type_stop_keyword(word)
            {
                *complete = true;
            }
            self.just_closed_if_brace = None;
            self.after_case_colon = false;
            return;
        }

        if let Some(Header::Enum { depths, named }) = self.headers.last_mut()
            && *depths == self.depths
        {
            if !*named {
                *named = true;
                self.just_closed_if_brace = None;
                self.after_case_colon = false;
                return;
            }
            self.headers.pop();
            self.blocks.push(OpenBlock::End);
        }

        if let Some(Header::Function { depths, stage }) = self.headers.last_mut()
            && *depths == self.depths
        {
            match stage {
                FnStage::BeforeParams => {
                    if !is_statement_keyword(word)
                        && !matches!(word, "end" | "else" | "elseif" | "until")
                    {
                        self.just_closed_if_brace = None;
                        self.after_case_colon = false;
                        return;
                    }
                    self.headers.pop();
                }
                FnStage::ReturnType { complete } => {
                    if !*complete && !is_type_stop_keyword(word) {
                        *complete = true;
                        self.just_closed_if_brace = None;
                        self.after_case_colon = false;
                        return;
                    }
                    self.headers.pop();
                }
                FnStage::AfterParams | FnStage::AfterReturnType => {
                    self.headers.pop();
                }
                FnStage::InParams => {}
            }
        }

        if matches!(
            self.headers.last(),
            Some(Header::Do { depths } | Header::Repeat { depths }) if *depths == self.depths
        ) {
            self.headers.pop();
        }

        if matches!(
            self.headers.last(),
            Some(Header::ElseBrace { depths }) if *depths == self.depths
        ) {
            if word == "if" {
                let depths = self.depths;
                self.headers.pop();
                self.headers.push(Header::If { depths });
                self.just_closed_if_brace = None;
                self.after_case_colon = false;
                return;
            }
            self.headers.pop();
        }

        if let Some(Header::CaseHead { depths, in_guard }) = self.headers.last_mut()
            && *depths == self.depths
            && word == "if"
            && !*in_guard
        {
            *in_guard = true;
            self.just_closed_if_brace = None;
            self.after_case_colon = false;
            return;
        }

        if let Some(Header::Match { depths, is_expr }) = self.headers.last().copied()
            && depths == self.depths
        {
            if word == "case" {
                self.headers.pop();
                self.blocks.push(OpenBlock::MatchEnd { is_expr });
                self.headers.push(Header::CaseHead {
                    depths,
                    in_guard: false,
                });
                self.just_closed_if_brace = None;
                self.after_case_colon = false;
                return;
            }
            if word == "default" && next_non_space(chars, next_idx) == Some(':') {
                self.headers.pop();
                self.blocks.push(OpenBlock::MatchEnd { is_expr });
                self.headers.push(Header::CaseHead {
                    depths,
                    in_guard: false,
                });
                self.just_closed_if_brace = None;
                self.after_case_colon = false;
                return;
            }
            if word == "end" {
                self.headers.pop();
                self.just_closed_if_brace = None;
                self.after_case_colon = false;
                return;
            }
        }

        if let Some(Header::For { depths, stage }) = self.headers.last_mut()
            && *depths == self.depths
            && word == "in"
            && *stage == ForStage::Vars
        {
            *stage = ForStage::Ready;
            self.just_closed_if_brace = None;
            self.after_case_colon = false;
            return;
        }

        if word == "case" && self.in_match_body() {
            self.pop_completed_expr_ifs();
            self.headers.push(Header::CaseHead {
                depths: self.depths,
                in_guard: false,
            });
            self.just_closed_if_brace = None;
            self.after_case_colon = false;
            return;
        }
        if word == "default" && self.in_match_body() && next_non_space(chars, next_idx) == Some(':')
        {
            self.pop_completed_expr_ifs();
            self.headers.push(Header::CaseHead {
                depths: self.depths,
                in_guard: false,
            });
            self.just_closed_if_brace = None;
            self.after_case_colon = false;
            return;
        }

        let closed_if = self.just_closed_if_brace.take();
        if word == "else" && closed_if == Some(self.depths) {
            self.headers.push(Header::ElseBrace {
                depths: self.depths,
            });
            self.after_case_colon = false;
            return;
        }
        if word == "elseif" && closed_if == Some(self.depths) {
            self.headers.push(Header::ElseIfBrace {
                depths: self.depths,
            });
            self.after_case_colon = false;
            return;
        }

        let depths = self.depths;
        match word {
            "if" => {
                if self.is_expr_position() {
                    self.note_expr_if_value();
                    self.blocks.push(OpenBlock::ExprIf {
                        depths,
                        phase: ExprIfPhase::Cond,
                    });
                } else {
                    self.pop_completed_expr_ifs();
                    self.headers.push(Header::If { depths });
                }
            }
            "then" => {
                if matches!(
                    self.headers.last(),
                    Some(Header::If { depths: d }) if *d == depths
                ) {
                    self.headers.pop();
                    self.blocks.push(OpenBlock::IfThen);
                } else if matches!(
                    self.headers.last(),
                    Some(Header::ElseIfThen { depths: d }) if *d == depths
                ) {
                    self.headers.pop();
                } else if let Some(OpenBlock::ExprIf { depths: d, phase }) = self.blocks.last_mut()
                    && *d == depths
                    && *phase == ExprIfPhase::Cond
                {
                    *phase = ExprIfPhase::Then;
                }
            }
            "elseif" => {
                self.pop_completed_expr_ifs();
                if let Some(OpenBlock::ExprIf { depths: d, phase }) = self.blocks.last_mut()
                    && *d == depths
                    && *phase == ExprIfPhase::Then
                {
                    *phase = ExprIfPhase::Cond;
                } else if matches!(self.blocks.last(), Some(OpenBlock::IfThen)) {
                    self.headers.push(Header::ElseIfThen { depths });
                } else {
                    self.headers.push(Header::ElseIfBrace { depths });
                }
            }
            "else" => {
                self.pop_completed_expr_ifs();
                if let Some(OpenBlock::ExprIf { depths: d, phase }) = self.blocks.last_mut()
                    && *d == depths
                    && *phase == ExprIfPhase::Then
                {
                    *phase = ExprIfPhase::ElseStart;
                } else if matches!(
                    self.headers.last(),
                    Some(Header::If { depths: d }) if *d == depths
                ) {
                    self.headers.pop();
                }
            }
            "function" => {
                self.note_expr_if_value();
                self.blocks.push(OpenBlock::End);
                self.headers.push(Header::Function {
                    depths,
                    stage: FnStage::BeforeParams,
                });
            }
            "while" => {
                self.pop_completed_expr_ifs();
                self.headers.push(Header::While { depths });
            }
            "for" => {
                self.pop_completed_expr_ifs();
                self.headers.push(Header::For {
                    depths,
                    stage: ForStage::Vars,
                });
            }
            "do" => {
                if matches!(
                    self.headers.last(),
                    Some(Header::While { depths: d } | Header::For { depths: d, .. })
                        if *d == depths
                ) {
                    self.headers.pop();
                    self.blocks.push(OpenBlock::End);
                } else {
                    self.pop_completed_expr_ifs();
                    self.blocks.push(OpenBlock::End);
                    self.headers.push(Header::Do { depths });
                }
            }
            "repeat" => {
                self.pop_completed_expr_ifs();
                self.blocks.push(OpenBlock::Repeat);
                self.headers.push(Header::Repeat { depths });
            }
            "end" => {
                self.pop_completed_expr_ifs();
                if matches!(
                    self.blocks.last(),
                    Some(OpenBlock::End | OpenBlock::IfThen | OpenBlock::MatchEnd { .. })
                ) {
                    self.blocks.pop();
                } else if matches!(
                    self.headers.last(),
                    Some(
                        Header::If { depths: d }
                            | Header::ElseIfThen { depths: d }
                            | Header::ElseIfBrace { depths: d }
                            | Header::While { depths: d }
                            | Header::For { depths: d, .. }
                            | Header::Match { depths: d, .. }
                            | Header::CaseHead { depths: d, .. }
                    ) if *d == depths
                ) {
                    self.headers.pop();
                }
            }
            "until" => {
                self.pop_completed_expr_ifs();
                if matches!(self.blocks.last(), Some(OpenBlock::Repeat)) {
                    self.blocks.pop();
                }
            }
            "match" => {
                if !is_decl_prev(&self.prev) && looks_like_match_header(chars, next_idx) {
                    let is_expr = self.is_expr_position();
                    if is_expr {
                        self.note_expr_if_value();
                    } else {
                        self.pop_completed_expr_ifs();
                    }
                    self.headers.push(Header::Match { depths, is_expr });
                } else {
                    self.note_expr_if_value();
                }
            }
            "enum" => {
                if !is_decl_prev(&self.prev) && looks_like_enum_header(chars, next_idx) {
                    self.pop_completed_expr_ifs();
                    self.headers.push(Header::Enum {
                        depths,
                        named: false,
                    });
                } else {
                    self.note_expr_if_value();
                }
            }
            "local" | "const" | "global" | "return" | "break" | "continue" | "defer" => {
                self.pop_completed_expr_ifs();
            }
            "and" | "or" => {
                self.note_expr_if_continuation();
            }
            "not" => {}
            _ => {
                self.note_expr_if_value();
            }
        }
        self.after_case_colon = false;
    }
}

/// The previous token after the symbol `ch`: `ch` itself, or a joined
/// multi-character operator (`->`, `??`, `..`, `...`, `==`, `!=`, `<=`, `>=`).
fn joined_symbol(prev: &str, ch: char) -> String {
    match (prev, ch) {
        ("-", '>') => "->".to_string(),
        ("?", '?') => "??".to_string(),
        (".", '.') => "..".to_string(),
        ("..", '.') => "...".to_string(),
        ("=", '=') => "==".to_string(),
        ("!", '=') => "!=".to_string(),
        ("~", '=') => "~=".to_string(),
        ("<", '=') => "<=".to_string(),
        (">", '=') => ">=".to_string(),
        ("/", '/') => "//".to_string(),
        _ => ch.to_string(),
    }
}

/// Whether `prev` ends a header expression right before a block-opening `{`
/// (as opposed to an operator or header keyword where `{` starts a table
/// literal, e.g. `if opts ?? {} {`, `for k, v in { a = 1 } {`).
fn can_precede_block_brace(prev: &str) -> bool {
    match prev {
        ")" | "]" | "}" | "\"" | "'" | "`" | "..." => true,
        "" | "if" | "elseif" | "while" | "for" | "in" | "match" | "return" | "and" | "or"
        | "not" | "until" | "then" | "do" | "else" | "local" | "const" | "global" => false,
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
            | "defer"
    )
}

fn is_type_stop_keyword(word: &str) -> bool {
    matches!(
        word,
        "end"
            | "do"
            | "then"
            | "else"
            | "elseif"
            | "until"
            | "return"
            | "defer"
            | "local"
            | "const"
            | "global"
            | "if"
            | "for"
            | "while"
            | "repeat"
    )
}

fn is_decl_prev(prev: &str) -> bool {
    matches!(
        prev,
        "local" | "const" | "global" | "function" | "enum" | "struct" | "type" | "for" | "as"
    )
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn skip_spaces_same_line(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    i
}

fn skip_whitespace(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

fn next_non_space(chars: &[char], i: usize) -> Option<char> {
    chars.get(skip_spaces_same_line(chars, i)).copied()
}

fn read_word(chars: &[char], i: usize) -> (String, usize) {
    let mut j = i;
    let mut out = String::new();
    while j < chars.len() && is_word_char(chars[j]) {
        out.push(chars[j]);
        j += 1;
    }
    (out, j)
}

/// If `chars[start..]` starts a long bracket `[=[`, returns `(level, after_open)`.
fn long_bracket_open(chars: &[char], start: usize) -> Option<(usize, usize)> {
    if chars.get(start) != Some(&'[') {
        return None;
    }
    let mut j = start + 1;
    let mut level = 0;
    while chars.get(j) == Some(&'=') {
        level += 1;
        j += 1;
    }
    (chars.get(j) == Some(&'[')).then_some((level, j + 1))
}

/// Scans from `start` for the closing `]=*]` matching `level`, returning
/// `(after_close, saw_newline)` if found.
fn find_long_bracket_close(chars: &[char], start: usize, level: usize) -> Option<(usize, bool)> {
    let mut j = start;
    let mut saw_newline = false;
    while j < chars.len() {
        if chars[j] == '\n' {
            saw_newline = true;
        } else if chars[j] == ']' {
            let mut k = j + 1;
            let mut eq = 0;
            while eq < level && chars.get(k) == Some(&'=') {
                eq += 1;
                k += 1;
            }
            if eq == level && chars.get(k) == Some(&']') {
                return Some((k + 1, saw_newline));
            }
        }
        j += 1;
    }
    None
}

fn looks_like_method_call(chars: &[char], i: usize) -> bool {
    let j = skip_spaces_same_line(chars, i);
    let (name, after) = read_word(chars, j);
    !name.is_empty() && chars.get(skip_spaces_same_line(chars, after)) == Some(&'(')
}

/// Whether `:` at `i - 1` inside a `case ... if <guard>` starts a method call
/// `obj:m(...)` that continues the guard rather than terminating the case head.
fn is_guard_method_call(chars: &[char], i: usize) -> bool {
    let j = skip_spaces_same_line(chars, i);
    let (name, after) = read_word(chars, j);
    if name.is_empty() || chars.get(after) != Some(&'(') {
        return false;
    }
    let mut depth = 1usize;
    let mut k = after + 1;
    while k < chars.len() && depth > 0 {
        match chars[k] {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        k += 1;
    }
    if depth != 0 {
        return false;
    }
    let k = skip_spaces_same_line(chars, k);
    let Some(&ch) = chars.get(k) else {
        return false;
    };
    if matches!(
        ch,
        ':' | '.'
            | '['
            | '('
            | '+'
            | '-'
            | '*'
            | '/'
            | '%'
            | '^'
            | '&'
            | '|'
            | '~'
            | '<'
            | '>'
            | '='
            | '!'
            | '?'
    ) {
        return true;
    }
    let (w, _) = read_word(chars, k);
    matches!(w.as_str(), "and" | "or")
}

/// Whether `match` at `i` is followed by a subject expression (not an
/// assignment, binary op, call `match(x)`, or clause keyword like `then`).
fn looks_like_match_header(chars: &[char], i: usize) -> bool {
    let j = skip_spaces_same_line(chars, i);
    let Some(&ch) = chars.get(j) else {
        return false;
    };
    if ch == '(' {
        let mut depth = 1usize;
        let mut k = j + 1;
        while k < chars.len() && depth > 0 {
            match chars[k] {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            k += 1;
        }
        if depth != 0 {
            return false;
        }
        let k = skip_whitespace(chars, k);
        if chars.get(k) == Some(&'{') {
            return true;
        }
        let (w, _) = read_word(chars, k);
        return matches!(w.as_str(), "case" | "default" | "end");
    }
    if matches!(ch, '"' | '\'' | '`') || long_bracket_open(chars, j).is_some() {
        return true;
    }
    if is_word_char(ch) {
        let (w, _) = read_word(chars, j);
        return !matches!(
            w.as_str(),
            "then"
                | "do"
                | "end"
                | "else"
                | "elseif"
                | "until"
                | "and"
                | "or"
                | "in"
                | "local"
                | "const"
                | "global"
                | "return"
                | "if"
                | "while"
                | "for"
                | "repeat"
                | "break"
                | "continue"
                | "defer"
        );
    }
    false
}

/// Whether `enum` at `i` starts an `enum Name ...` declaration rather than
/// naming an ordinary variable (`enum = 1`, `enum.x = 1`, `enum(x)`).
fn looks_like_enum_header(chars: &[char], i: usize) -> bool {
    let j = skip_spaces_same_line(chars, i);
    let Some(&ch) = chars.get(j) else {
        return false;
    };
    if !(ch.is_ascii_alphabetic() || ch == '_') {
        return false;
    }
    let (name, after) = read_word(chars, j);
    if is_statement_keyword(&name) || matches!(name.as_str(), "end" | "else" | "elseif" | "until") {
        return false;
    }
    let k = skip_spaces_same_line(chars, after);
    !matches!(
        chars.get(k),
        Some(
            '=' | ',' | '(' | '.' | '[' | ':' | '+' | '-' | '*' | '/' | '%' | '^' | '&' | '|' | '?'
        )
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
    fn test_readline_defer() {
        let mut engine = ReadLineEngine::new();
        assert_eq!(engine.feed_line("defer f()\n"), ChunkStatus::Complete);
        engine.take_chunk();
        for (open, close) in [("defer do\n", "end\n"), ("defer {\n", "}\n")] {
            let status = engine.feed_line(open);
            assert!(matches!(status, ChunkStatus::Incomplete { .. }), "{open}");
            let status = engine.feed_line("f()\n");
            assert!(matches!(status, ChunkStatus::Incomplete { .. }), "{open}");
            assert_eq!(engine.feed_line(close), ChunkStatus::Complete, "{open}");
            engine.take_chunk();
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

    #[test]
    fn test_readline_struct_literals_and_table_calls() {
        // `Vector { x = 1 }` inside a function body must NOT close the
        // function header as a brace block.
        let mut engine = ReadLineEngine::new();
        assert!(matches!(
            engine.feed_line("function f() print(Vector { x = 1 })\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("end\n"), ChunkStatus::Complete);
        let _ = engine.take_chunk();

        // Multi-line struct literal waits for `}` and completes there.
        assert!(matches!(
            engine.feed_line("local v = Vector {\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("    x = 1,\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("}\n"), ChunkStatus::Complete);
        let _ = engine.take_chunk();

        // `elseif f { x = 1 } then` inside a `then-end` `if` stays balanced.
        assert!(matches!(
            engine.feed_line("if a then\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("elseif f { x = 1 } then\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("    print(1)\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("end\n"), ChunkStatus::Complete);
    }

    #[test]
    fn test_readline_if_and_match_expressions() {
        let mut engine = ReadLineEngine::new();
        assert_eq!(
            engine.feed_line("local x = if true then 1 else 2\n"),
            ChunkStatus::Complete
        );
        let _ = engine.take_chunk();

        assert_eq!(
            engine.feed_line("f(if a then 1 else 2)\n"),
            ChunkStatus::Complete
        );
        let _ = engine.take_chunk();

        // Multi-line if-expression submits once `else <expr>` completes.
        assert!(matches!(
            engine.feed_line("local x = if true then\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("    1\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("else\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("    2\n"), ChunkStatus::Complete);
        let _ = engine.take_chunk();

        // Braced and `end`-terminated match blocks and expressions.
        assert!(matches!(
            engine.feed_line("match x {\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("    case Point { x, y } if x > 0: print(x)\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("}\n"), ChunkStatus::Complete);
        let _ = engine.take_chunk();

        assert!(matches!(
            engine.feed_line("local y = match x\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("    case 1: if a then 1 else 2\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert!(matches!(
            engine.feed_line("    default: 0\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("end\n"), ChunkStatus::Complete);
    }

    #[test]
    fn test_readline_long_brackets_and_parser_test_file() {
        // Unbalanced keywords inside long-bracket strings and comments must be ignored.
        let mut engine = ReadLineEngine::new();
        assert!(matches!(
            engine.feed_line("local s = [[\nif ok > 5\nend\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("]]\n"), ChunkStatus::Complete);
        let _ = engine.take_chunk();

        assert!(matches!(
            engine.feed_line("local s = [=[\n]] if a then\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("]=]\n"), ChunkStatus::Complete);
        let _ = engine.take_chunk();

        assert!(matches!(
            engine.feed_line("--[[\nif a then\n"),
            ChunkStatus::Incomplete { .. }
        ));
        assert_eq!(engine.feed_line("]]\n"), ChunkStatus::Complete);
        let _ = engine.take_chunk();

        // Feeding the entire bootstrap parser test suite (which contains
        // multi-line `[[ ... ]]` snippets with intentional syntax errors)
        // must finish Complete.
        let parser_tests = include_str!("../../bootstrap/tests/parser.nyk");
        let mut full = ReadLineEngine::new();
        let mut status = ChunkStatus::Empty;
        for line in parser_tests.split_inclusive('\n') {
            status = full.feed_line(line);
        }
        assert_eq!(status, ChunkStatus::Complete);
    }
}
