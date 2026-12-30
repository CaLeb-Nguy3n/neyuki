//! The parser.

pub mod action_helper;
mod case_pattern;
pub mod error;
pub mod expr;
pub mod readline;
pub mod stmt;
pub mod tokenizer;
pub mod types;

pub use crate::ast::*;
pub use action_helper::ActionHelper;
pub use error::ParseError;
pub use readline::ReadLineEngine;
pub use tokenizer::{DocComment, TokenizerEngine};

use crate::lexer::Token;

/// How deeply statements and expressions may nest. Every later pass (sema,
/// folding, codegen, the IR builder) recurses over the tree, so this bounds
/// their recursion too. Binary operator chains count one level per operator,
/// since `a + b + c` builds a left-deep tree even though parsing it does not
/// recurse.
pub(crate) const MAX_PARSE_DEPTH: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParserSnapshot {
    pub pos: usize,
    pub depth: usize,
    marks: usize,
    brace_block_opens: usize,
    match_braces: usize,
    unbraced_match_lines: usize,
    braced_fn_lines: usize,
}

/// Parser-derived block facts for `neyuki fmt` so struct literals and table
/// calls (`Vector { x = 1 }`, `f { x = 1 }`) are never mistaken for brace
/// blocks.
#[derive(Clone, Debug, Default)]
pub(crate) struct FmtHints {
    pub block_brace_lines: std::collections::HashSet<usize>,
    pub opens_brace_block_lines: std::collections::HashSet<usize>,
    pub opens_match_brace_lines: std::collections::HashSet<usize>,
    pub opens_match_end_lines: std::collections::HashSet<usize>,
    pub braced_fn_lines: std::collections::HashSet<usize>,
}

/// Where a block's delimiters sit in the token stream, recorded as the
/// parser reads each block so `neyuki fmt` can switch a file between the
/// `then`/`do` ... `end` and `{ ... }` spellings. Every number is an index
/// into the parser's tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockMark {
    /// A function body, `do` block or `while`/`for` body. `open` is the `{`
    /// or the `do` keyword (`has_keyword`); for an `end` block without a
    /// keyword it is the first body token, which no delimiter precedes.
    Body {
        braced: bool,
        has_keyword: bool,
        open: usize,
        close: usize,
    },
    /// `repeat ... until`, with `open` the `{` or the `repeat` keyword and
    /// `close` the `}` or the `until` keyword.
    Repeat {
        braced: bool,
        open: usize,
        close: usize,
    },
    /// An `if` chain. `opens` are the `then` keywords or `{`s, `closes` the
    /// `}`s (braced only), `joints` the `elseif`/`else` keywords, `end` the
    /// closing `end` (unbraced only) and `else_if` the `if` of a braced
    /// `else if`.
    If {
        braced: bool,
        opens: Vec<usize>,
        closes: Vec<usize>,
        joints: Vec<usize>,
        end: Option<usize>,
        else_if: Option<usize>,
    },
}

#[derive(Clone, Debug, Default)]
pub struct ParserStats {
    pub tokens_total: usize,
    pub statements_parsed: usize,
}

#[derive(Clone, Debug)]
pub struct Parser {
    pub(crate) tokens: Vec<Token>,
    pub(crate) lex_error: Option<String>,
    pub(crate) pos: usize,
    pub(crate) depth: usize,
    pub(crate) span_pool: SpanPool,
    pub(crate) attribute_pool: AttributePool,
    pub(crate) match_pool: MatchPool,
    pub(crate) errors: Vec<ParseError>,
    pub(crate) recovering: bool,
    pub(crate) statements_count: usize,
    pub(crate) case_colon_pos: Option<usize>,
    /// Set while the next statement is one of the file's own, so `export type`
    /// can tell it from one nested in a block.
    pub(crate) top_level_stmt: bool,
    pub(crate) block_marks: Vec<BlockMark>,
    pub(crate) brace_block_opens: Vec<usize>,
    pub(crate) match_braces: Vec<usize>,
    pub(crate) unbraced_match_lines: Vec<usize>,
    pub(crate) braced_fn_lines: Vec<usize>,
    /// Statements a declaration expanded into after the one `parse_statement`
    /// returned (`local { a, b } = t` is a hidden local plus one local per
    /// name). The block loops take them right after that statement.
    pub(crate) pending: Vec<Stmt>,
    /// Statements a function's destructured parameters expand into; the
    /// caller of `parse_param_list` puts them at the start of the body.
    pub(crate) prologue: Vec<Stmt>,
    /// Set while a header such as `if cond {` is being read, where a `{`
    /// after an expression opens the body instead of passing a table:
    /// `f { ... }` calls `f` with a table everywhere else. Brackets,
    /// parentheses, table constructors and function bodies clear it.
    pub(crate) no_table_call: bool,
    /// What a `?` at the cursor would return from.
    pub(crate) try_scope: TryScope,
}

/// Where the parser is, for a postfix `?`, which returns from a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TryScope {
    /// Outside every function: there is nothing to return from.
    TopLevel,
    Function,
    /// The default of a struct field, which runs when the struct is built.
    StructDefault,
    /// A `defer` block, which can only be left through its end.
    DeferBlock,
}

/// Words reserved for features to come. The tokenizer reads them as names,
/// so they stay usable as field, method and key names (`coroutine.yield`,
/// `{ import = i }`), but they cannot name a variable.
pub(crate) const FUTURE_KEYWORDS: &[&str] = &[
    "async",
    "await",
    "export",
    "impl",
    "import",
    "interface",
    "trait",
    "yield",
];

/// Whether `word`, read as a token of `kind`, cannot name a variable: a
/// keyword other than `type`, which stays usable for the built-in `type`
/// function, or a word reserved for future use.
pub(crate) fn is_reserved_name(kind: &str, word: &str) -> bool {
    (kind == "keyword" && word != "type") || FUTURE_KEYWORDS.contains(&word)
}

/// The error for a reserved word written where a variable name belongs.
pub(crate) fn reserved_word_error(line: usize, word: &str) -> String {
    if FUTURE_KEYWORDS.contains(&word) {
        format!("[line {line}] '{word}' is reserved for future use and cannot be used as a name")
    } else {
        format!("[line {line}] '{word}' is a reserved word and cannot be used as a name")
    }
}

/// Parses `source` and returns its tokens with the position of every block's
/// delimiters, for `neyuki fmt`.
pub fn block_marks(source: &str) -> Result<(Vec<Token>, Vec<BlockMark>), String> {
    let mut parser = Parser::new(source);
    parser.parse_program()?;
    Ok((parser.tokens, parser.block_marks))
}

/// Parses `source` and returns line-level block hints for `neyuki fmt`.
pub(crate) fn fmt_hints(source: &str) -> Result<FmtHints, String> {
    let mut parser = Parser::new(source);
    parser.parse_program()?;
    let tokens = &parser.tokens;
    let is_last_on_line = |idx: usize| -> bool {
        let Some(tok) = tokens.get(idx) else {
            return false;
        };
        tokens
            .get(idx + 1)
            .is_none_or(|next| next.line != tok.line || next.kind == "eof")
    };
    let mut hints = FmtHints::default();
    for idx in parser.brace_block_opens {
        if let Some(tok) = tokens.get(idx) {
            hints.block_brace_lines.insert(tok.line);
            if is_last_on_line(idx) {
                hints.opens_brace_block_lines.insert(tok.line);
            }
        }
    }
    for idx in parser.match_braces {
        if let Some(tok) = tokens.get(idx)
            && is_last_on_line(idx)
        {
            hints.opens_match_brace_lines.insert(tok.line);
        }
    }
    hints
        .opens_match_end_lines
        .extend(parser.unbraced_match_lines);
    hints.braced_fn_lines.extend(parser.braced_fn_lines);
    Ok(hints)
}

/// Whether `source` parses completely as a block-header expression (where
/// top-level `f { ... }` table calls are disallowed because `{` starts a
/// block body).
pub(crate) fn header_expr_consumes_all(source: &str) -> bool {
    let mut parser = Parser::new(source);
    parser.lex_error.is_none() && expr::parse_header_expr(&mut parser).is_ok() && parser.is_eof()
}

impl Parser {
    pub fn new(source: &str) -> Self {
        let mut tokenizer = TokenizerEngine::new(source);
        let (tokens, lex_error) = match tokenizer.tokenize() {
            Ok(tokens) => (tokens, None),
            Err(err) => (vec![Self::eof_token()], Some(err)),
        };
        Self {
            tokens,
            lex_error,
            pos: 0,
            depth: 0,
            span_pool: SpanPool::new(),
            attribute_pool: AttributePool::new(),
            match_pool: MatchPool::default(),
            errors: Vec::new(),
            recovering: false,
            statements_count: 0,
            case_colon_pos: None,
            top_level_stmt: false,
            block_marks: Vec::new(),
            brace_block_opens: Vec::new(),
            match_braces: Vec::new(),
            unbraced_match_lines: Vec::new(),
            braced_fn_lines: Vec::new(),
            pending: Vec::new(),
            prologue: Vec::new(),
            no_table_call: false,
            try_scope: TryScope::TopLevel,
        }
    }

    pub fn with_comments(source: &str) -> (Self, Vec<DocComment>) {
        let mut tokenizer = TokenizerEngine::new(source);
        let ((tokens, comments), lex_error) = match tokenizer.tokenize_with_comments() {
            Ok(lexed) => (lexed, None),
            Err(err) => ((vec![Self::eof_token()], Vec::new()), Some(err)),
        };
        (
            Self {
                tokens,
                lex_error,
                pos: 0,
                depth: 0,
                span_pool: SpanPool::new(),
                attribute_pool: AttributePool::new(),
                match_pool: MatchPool::default(),
                errors: Vec::new(),
                recovering: false,
                statements_count: 0,
                case_colon_pos: None,
                top_level_stmt: false,
                block_marks: Vec::new(),
                brace_block_opens: Vec::new(),
                match_braces: Vec::new(),
                unbraced_match_lines: Vec::new(),
                braced_fn_lines: Vec::new(),
                pending: Vec::new(),
                prologue: Vec::new(),
                no_table_call: false,
                try_scope: TryScope::TopLevel,
            },
            comments,
        )
    }

    fn eof_token() -> Token {
        Token {
            kind: "eof",
            value: String::new(),
            line: 1,
            col: 1,
        }
    }

    /// Enters one nesting level, failing once `MAX_PARSE_DEPTH` is reached.
    /// Callers restore `depth` when the nested construct is done.
    pub(crate) fn enter(&mut self) -> Result<(), String> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(format!(
                "[line {}] parse recursion depth limit ({}) exceeded",
                self.peek().line,
                MAX_PARSE_DEPTH
            ));
        }
        self.depth += 1;
        Ok(())
    }

    pub fn snapshot(&self) -> ParserSnapshot {
        ParserSnapshot {
            pos: self.pos,
            depth: self.depth,
            marks: self.block_marks.len(),
            brace_block_opens: self.brace_block_opens.len(),
            match_braces: self.match_braces.len(),
            unbraced_match_lines: self.unbraced_match_lines.len(),
            braced_fn_lines: self.braced_fn_lines.len(),
        }
    }

    pub fn rollback(&mut self, snapshot: ParserSnapshot) {
        self.pos = snapshot.pos;
        self.depth = snapshot.depth;
        self.block_marks.truncate(snapshot.marks);
        self.brace_block_opens.truncate(snapshot.brace_block_opens);
        self.match_braces.truncate(snapshot.match_braces);
        self.unbraced_match_lines
            .truncate(snapshot.unbraced_match_lines);
        self.braced_fn_lines.truncate(snapshot.braced_fn_lines);
    }

    pub fn commit(&mut self, _snapshot: ParserSnapshot) {}

    pub fn synchronize(&mut self) {
        self.synchronize_from(self.pos.saturating_add(1), &[]);
    }

    pub(crate) fn synchronize_from(&mut self, stmt_start: usize, stop_words: &[&str]) {
        let err_line = self.peek().line;
        while !self.is_eof() {
            if self.check_symbol(";") {
                self.pos += 1;
                return;
            }
            if stop_words
                .iter()
                .any(|w| self.check_word(w) || self.check_symbol(w))
            {
                return;
            }
            if self.pos > stmt_start
                && (ActionHelper::is_statement_sync_token(self.peek())
                    || (self.peek().line > err_line && self.starts_statement_on_new_line()))
            {
                return;
            }
            self.pos += 1;
        }
    }

    fn starts_statement_on_new_line(&self) -> bool {
        let tok = self.peek();
        if tok.kind == "name" {
            return true;
        }
        if tok.kind == "symbol" && tok.value == "#" {
            return self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|next| next.kind == "symbol" && next.value == "[");
        }
        false
    }

    pub fn record_error(&mut self, err: ParseError) {
        let duplicate = self.errors.last().is_some_and(|prev| {
            prev.line == err.line && prev.col == err.col && prev.message == err.message
        });
        if !duplicate {
            self.errors.push(err);
        }
    }

    pub fn record_error_msg(&mut self, msg: &str) {
        let err = ParseError::from_parser_message(msg, self.peek());
        self.record_error(err);
    }

    pub fn errors(&self) -> &[ParseError] {
        &self.errors
    }

    pub fn attribute_pool(&self) -> &AttributePool {
        &self.attribute_pool
    }

    pub fn take_attribute_pool(&mut self) -> AttributePool {
        std::mem::take(&mut self.attribute_pool)
    }

    pub fn take_match_pool(&mut self) -> MatchPool {
        std::mem::take(&mut self.match_pool)
    }

    pub(crate) fn expect_symbol_or_recover(&mut self, value: &str) -> Result<(), String> {
        if !self.recovering {
            return self.expect_symbol(value);
        }
        if self.match_symbol(value) {
            return Ok(());
        }
        let msg = format!("[line {}] expected symbol {:?}", self.peek().line, value);
        self.record_error_msg(&msg);
        Ok(())
    }

    pub(crate) fn expect_keyword_or_recover(&mut self, value: &str) -> Result<(), String> {
        if !self.recovering {
            return self.expect_keyword(value);
        }
        if self.match_keyword(value) {
            return Ok(());
        }
        let tok = self.peek();
        let msg = format!(
            "[line {}] expected keyword {:?}, got {:?}",
            tok.line, value, tok.value
        );
        self.record_error_msg(&msg);
        Ok(())
    }

    pub fn stats(&self) -> ParserStats {
        ParserStats {
            tokens_total: self.tokens.len(),
            statements_parsed: self.statements_count,
        }
    }

    pub fn current_loc(&self) -> SourceLocation {
        let tok = &self.tokens[self.pos.min(self.tokens.len().saturating_sub(1))];
        SourceLocation::new(tok.line as u32, tok.col as u32)
    }

    pub fn record_span(&mut self, id: NodeId, start: SourceLocation) {
        let end = self.current_loc();
        self.span_pool.insert(id, Span::new(start, end));
    }

    pub fn span_pool(&self) -> &SpanPool {
        &self.span_pool
    }

    pub fn span_pool_mut(&mut self) -> &mut SpanPool {
        &mut self.span_pool
    }

    pub fn parse_program(&mut self) -> Result<(Vec<Stmt>, SpanPool), String> {
        if let Some(err) = self.lex_error.take() {
            return Err(err);
        }
        let mut program = Vec::new();
        while !self.is_eof() {
            if self.check_keyword("end")
                || self.check_keyword("else")
                || self.check_keyword("elseif")
                || self.check_keyword("until")
            {
                let tok = self.peek();
                return Err(format!(
                    "[line {}] unexpected '{}' outside block",
                    tok.line, tok.value
                ));
            }

            if self.check_symbol(";") {
                self.pos += 1;
                continue;
            }

            self.top_level_stmt = true;
            let stmt = self.parse_statement()?;
            program.push(stmt);
            program.append(&mut self.pending);
            self.consume_semicolon_if_any();
        }
        Ok((program, std::mem::take(&mut self.span_pool)))
    }

    /// Parses the full program, collecting syntax errors and recovering at
    /// statement and block boundaries so multiple errors and partial ASTs are
    /// returned together (used by `neyuki lint` and `neyuki lsp`).
    pub fn parse_program_with_recovery(
        &mut self,
    ) -> (Vec<Stmt>, SpanPool, AttributePool, Vec<ParseError>) {
        if let Some(err) = self.lex_error.take() {
            self.record_error_msg(&err);
            return (
                Vec::new(),
                std::mem::take(&mut self.span_pool),
                std::mem::take(&mut self.attribute_pool),
                std::mem::take(&mut self.errors),
            );
        }

        let prev_recovering = self.recovering;
        self.recovering = true;
        let mut program = Vec::new();
        while !self.is_eof() {
            if self.check_symbol(";") {
                self.pos += 1;
                continue;
            }

            if self.check_keyword("end")
                || self.check_symbol("}")
                || self.check_keyword("else")
                || self.check_keyword("elseif")
                || self.check_keyword("until")
            {
                let tok = self.peek().clone();
                let msg = format!(
                    "[line {}] unexpected '{}' outside block",
                    tok.line, tok.value
                );
                self.record_error_msg(&msg);
                self.pos += 1;
                continue;
            }

            let stmt_start = self.pos;
            self.top_level_stmt = true;
            match self.parse_statement() {
                Ok(stmt) => {
                    program.push(stmt);
                    program.append(&mut self.pending);
                    self.consume_semicolon_if_any();
                }
                Err(err) => {
                    self.record_error_msg(&err);
                    self.synchronize_from(stmt_start, &[]);
                }
            }
        }
        self.recovering = prev_recovering;
        (
            program,
            std::mem::take(&mut self.span_pool),
            std::mem::take(&mut self.attribute_pool),
            std::mem::take(&mut self.errors),
        )
    }

    pub fn parse_statement(&mut self) -> Result<Stmt, String> {
        let stmt = stmt::parse_statement(self)?;
        self.statements_count += 1;
        Ok(stmt)
    }

    pub fn parse_expr(&mut self) -> Result<Expr, String> {
        expr::parse_expr(self)
    }

    pub fn parse_type_expr(&mut self) -> Result<crate::ast::ty::TypeExpr, String> {
        types::parse_type_expr(self)
    }

    pub fn advance_token(&mut self) -> Token {
        let token = self.peek().clone();
        self.pos += 1;
        token
    }

    pub fn consume_semicolon_if_any(&mut self) {
        while self.match_symbol(";") {}
    }

    pub fn match_symbol(&mut self, value: &str) -> bool {
        if self.peek().kind == "symbol" && self.peek().value == value {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    pub fn expect_symbol(&mut self, value: &str) -> Result<(), String> {
        if !self.match_symbol(value) {
            let tok = self.peek();
            Err(format!(
                "[line {}] expected symbol {:?}, got {:?}",
                tok.line, value, tok.value
            ))
        } else {
            Ok(())
        }
    }

    pub fn expect_keyword(&mut self, value: &str) -> Result<(), String> {
        if !self.match_keyword(value) {
            let tok = self.peek();
            Err(format!(
                "[line {}] expected keyword {:?}, got {:?}",
                tok.line, value, tok.value
            ))
        } else {
            Ok(())
        }
    }

    pub fn match_keyword(&mut self, value: &str) -> bool {
        if self.peek().kind == "keyword" && self.peek().value == value {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    pub fn check_keyword(&self, value: &str) -> bool {
        self.peek().kind == "keyword" && self.peek().value == value
    }

    pub fn check_word(&self, value: &str) -> bool {
        (self.peek().kind == "keyword" || self.peek().kind == "name") && self.peek().value == value
    }

    pub fn match_word(&mut self, value: &str) -> bool {
        if self.check_word(value) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    pub fn expect_word(&mut self, value: &str) -> Result<(), String> {
        if !self.match_word(value) {
            Err(format!(
                "[line {}] expected '{}', got {:?}",
                self.peek().line,
                value,
                self.peek().value
            ))
        } else {
            Ok(())
        }
    }

    /// A name that declares or reads a variable: any identifier, but no
    /// reserved word (see `is_reserved_name`). Field, method and key names
    /// take `expect_name`, so `t.end` and `{ end = 1 }` keep working.
    pub fn expect_binding_name(&mut self) -> Result<String, String> {
        let token = self.peek();
        if is_reserved_name(token.kind, &token.value) {
            return Err(reserved_word_error(token.line, &token.value));
        }
        self.expect_name()
    }

    pub fn expect_name(&mut self) -> Result<String, String> {
        let token = self.peek().clone();
        if token.kind == "name" || token.kind == "keyword" {
            self.pos += 1;
            Ok(token.value)
        } else {
            Err(format!(
                "[line {}] expected name, got {:?}",
                token.line, token.value
            ))
        }
    }

    pub fn check_symbol(&self, value: &str) -> bool {
        self.peek().kind == "symbol" && self.peek().value == value
    }

    pub fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    pub fn is_eof(&self) -> bool {
        self.peek().kind == "eof"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_assignment_and_call() {
        let mut parser = Parser::new("local msg = \"hello\"\nprint(msg)");
        let (program, _pool) = parser.parse_program().expect("failed to parse");

        assert_eq!(
            program,
            vec![
                Stmt::Local {
                    id: NodeId::next(),
                    name: "msg".to_string(),
                    is_const: false,
                    is_global: false,
                    type_name: None,
                    initializer: Some(Expr::string("hello")),
                },
                Stmt::Expr {
                    id: NodeId::next(),
                    expr: Expr::Call {
                        id: NodeId::next(),
                        callee: Box::new(Expr::Variable {
                            id: NodeId::next(),
                            name: "print".to_string(),
                        }),
                        args: vec![Expr::Variable {
                            id: NodeId::next(),
                            name: "msg".to_string(),
                        }],
                    },
                },
            ]
        );
    }

    #[test]
    fn parses_typed_local_and_function_bindings() {
        let mut parser = Parser::new(
            "local small: int = 2\nconst function divide(a: int, b: int): int\n    return a // b\nend",
        );
        let (program, _pool) = parser.parse_program().expect("failed to parse");

        assert_eq!(
            program[0],
            Stmt::Local {
                id: NodeId::next(),
                name: "small".to_string(),
                is_const: false,
                is_global: false,
                type_name: Some("int".to_string()),
                initializer: Some(Expr::int(2)),
            }
        );

        assert!(matches!(program[1], Stmt::Function { .. }));
    }

    #[test]
    fn parses_dotted_const_binding_as_assignment() {
        let mut parser = Parser::new("const math.e = 1");
        let (program, _pool) = parser.parse_program().expect("failed to parse");

        assert_eq!(
            program,
            vec![Stmt::Assign {
                id: NodeId::next(),
                target: AssignTarget::Member {
                    object: Box::new(Expr::Variable {
                        id: NodeId::next(),
                        name: "math".to_string(),
                    }),
                    field: "e".to_string(),
                },
                value: Expr::int(1),
                is_const: true,
            }]
        );
    }

    #[test]
    fn parses_immediately_invoked_function_expression() {
        let mut parser = Parser::new("local value = (function() return 1 end)()");
        let (program, _pool) = parser.parse_program().expect("failed to parse");

        assert!(matches!(
            program.first(),
            Some(Stmt::Local {
                initializer: Some(Expr::Call { .. }),
                ..
            })
        ));
    }

    #[test]
    fn parses_compound_and_multiple_assignment() {
        let mut parser = Parser::new("n += 2\na, b = b, a");
        let (program, _pool) = parser.parse_program().expect("failed to parse");

        assert_eq!(
            program[0],
            Stmt::Assign {
                id: NodeId::next(),
                target: AssignTarget::Variable("n".to_string()),
                value: Expr::Binary {
                    id: NodeId::next(),
                    left: Box::new(Expr::Variable {
                        id: NodeId::next(),
                        name: "n".to_string(),
                    }),
                    op: BinOp::Add,
                    right: Box::new(Expr::int(2)),
                },
                is_const: false,
            }
        );
        assert_eq!(
            program[1],
            Stmt::AssignMany {
                id: NodeId::next(),
                targets: vec![
                    AssignTarget::Variable("a".to_string()),
                    AssignTarget::Variable("b".to_string()),
                ],
                values: vec![
                    Expr::Variable {
                        id: NodeId::next(),
                        name: "b".to_string(),
                    },
                    Expr::Variable {
                        id: NodeId::next(),
                        name: "a".to_string(),
                    },
                ],
            }
        );
    }

    #[test]
    fn parses_dotted_typed_function_bindings() {
        let mut parser = Parser::new(
            "function math.random(min: number, max: number): number\n    return 1\nend",
        );
        let (program, _pool) = parser.parse_program().expect("failed to parse");

        assert_eq!(
            program[0],
            Stmt::Function {
                id: NodeId::next(),
                name: Some("math.random".to_string()),
                is_const: false,
                is_global: false,
                params: vec![
                    Param {
                        name: "min".to_string(),
                        type_name: Some("number".to_string()),
                        variadic: false,
                    },
                    Param {
                        name: "max".to_string(),
                        type_name: Some("number".to_string()),
                        variadic: false,
                    },
                ],
                return_type: Some("number".to_string()),
                body: vec![Stmt::Return {
                    id: NodeId::next(),
                    values: vec![Expr::int(1)],
                }],
            }
        );
    }

    #[test]
    fn parses_typed_variadic_parameter_and_increment() {
        let mut parser = Parser::new(
            "function collect(first: number, ...: number): number\n    local total = first\n    total++\n    total--\n    return total\nend",
        );
        let (program, _pool) = parser.parse_program().expect("failed to parse");

        let Stmt::Function { params, body, .. } = &program[0] else {
            panic!("expected function");
        };
        assert_eq!(
            params[1],
            Param {
                name: "...".to_string(),
                type_name: Some("number".to_string()),
                variadic: true,
            }
        );
        assert!(matches!(body[1], Stmt::Increment { amount: 1, .. }));
        assert!(matches!(body[2], Stmt::Increment { amount: -1, .. }));
    }

    #[test]
    fn parses_numeric_for_loop() {
        let mut parser = Parser::new("for i = 1, 10, 2 do\n    print(i)\nend");
        let (program, _pool) = parser.parse_program().expect("failed to parse");

        assert!(matches!(
            &program[0],
            Stmt::NumericFor {
                data,
                ..
            } if data.var == "i" && data.step.is_some() && data.body.len() == 1
        ));
    }

    #[test]
    fn parses_anonymous_function_expression() {
        let mut parser = Parser::new("table.sort(numbers, function(a, b) return a < b end)");
        let (program, _pool) = parser.parse_program().expect("failed to parse");

        assert!(matches!(
            &program[0],
            Stmt::Expr {
                expr: Expr::Call { args, .. },
                ..
            } if matches!(args.get(1), Some(Expr::Function { params, body, .. })
                if params.len() == 2 && body.len() == 1)
        ));
    }

    #[test]
    fn brace_blocks_parse_like_keyword_blocks() {
        let parse = |src: &str| {
            Parser::new(src)
                .parse_program()
                .unwrap_or_else(|err| panic!("failed to parse {src:?}: {err}"))
                .0
        };
        let pairs = [
            (
                "local function abc(a) { return a }",
                "local function abc(a) return a end",
            ),
            (
                "function T:m(x): number { return x }",
                "function T:m(x): number return x end",
            ),
            (
                "function f(): {number} { return {1} }",
                "function f(): {number} return {1} end",
            ),
            (
                "local f = function(a: string?): string? { return a }",
                "local f = function(a: string?): string? return a end",
            ),
            ("while true { break }", "while true do break end"),
            (
                "for i = 1, 10, 2 { print(i) }",
                "for i = 1, 10, 2 do print(i) end",
            ),
            (
                "for k, v in pairs(t) { print(k, v) }",
                "for k, v in pairs(t) do print(k, v) end",
            ),
            ("do { local x = {} }", "do local x = {} end"),
            (
                "repeat { n = n + 1 } until n > 3",
                "repeat n = n + 1 until n > 3",
            ),
            ("if t ?? {} { return }", "if t ?? {} then return end"),
            (
                "if a { x() } elseif b { y() } else { z() }",
                "if a then x() elseif b then y() else z() end",
            ),
            (
                "if a { x() } else if b { y() } else { z() }",
                "if a then x() else if b then y() else z() end end",
            ),
            (
                "enum Color { Red, Green(v) }",
                "enum Color Red, Green(v) end",
            ),
        ];
        for (braces, keywords) in pairs {
            assert_eq!(parse(braces), parse(keywords), "{braces:?}");
        }
    }

    #[test]
    fn brace_match_and_errors() {
        let mut parser = Parser::new(
            "match x {\ncase 1: print(\"one\")\ndefault: print(\"other\")\n}\nprint(x)",
        );
        let (program, _pool) = parser.parse_program().expect("failed to parse");
        assert_eq!(program.len(), 2);

        // A brace `if` has brace branches throughout, and blocks must close.
        for src in [
            "if a { x() } else z() end",
            "if a { x() } elseif b then y() end",
            "while true { break",
            "if a then x() }",
        ] {
            assert!(Parser::new(src).parse_program().is_err(), "{src:?}");
        }
    }

    #[test]
    fn test_parser_returns_err_on_depth_limit() {
        // Deeply nested parentheses past the limit should return Err, not panic
        let mut expr = "1".to_string();
        for _ in 0..super::MAX_PARSE_DEPTH + 10 {
            expr = format!("({})", expr);
        }
        let mut parser = Parser::new(&expr);
        let res = parser.parse_program();
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("parse recursion depth limit"));
    }

    #[test]
    fn test_parser_limits_nested_blocks_and_operator_chains() {
        let depth = super::MAX_PARSE_DEPTH + 10;
        let blocks = format!(
            "{}print(1){}",
            "if true then\n".repeat(depth),
            "\nend".repeat(depth)
        );
        let chain = format!("local x = 1{}", " + 1".repeat(depth));
        for source in [blocks, chain] {
            let err = Parser::new(&source).parse_program().unwrap_err();
            assert!(err.contains("parse recursion depth limit"), "{}", err);
        }
        // Chains well inside the limit still parse.
        let fine = format!("local x = 1{}", " + 1".repeat(100));
        assert!(Parser::new(&fine).parse_program().is_ok());
    }

    #[test]
    fn test_parser_reports_lexer_errors() {
        let err = Parser::new("print(\"abc").parse_program().unwrap_err();
        assert!(err.contains("unfinished string literal"), "{}", err);
    }

    #[test]
    fn test_parser_returns_err_on_syntax_errors() {
        let mut p1 = Parser::new("local x =");
        assert!(p1.parse_program().is_err());

        let mut p2 = Parser::new("if x then");
        assert!(p2.parse_program().is_err());

        let mut p3 = Parser::new("for i in do end");
        assert!(p3.parse_program().is_err());
    }

    #[test]
    fn test_reserved_words_are_not_names() {
        for src in [
            "local end = 1",
            "local a, while = 1, 2",
            "print(end)",
            "local x = and",
            "function f(do) end",
            "for in = 1, 2 do end",
            "for k, then in pairs({}) do end",
            "local { end } = t",
            "local { a as for } = t",
            "local nil = 1",
            "local defer = 1",
            "print(defer)",
        ] {
            let err = Parser::new(src).parse_program().unwrap_err();
            assert!(err.contains("is a reserved word"), "{src}: {err}");
        }
        // Fields, methods, keys and renamed destructuring may use them, and
        // `type` stays a name for the built-in function.
        for src in [
            "local t = { end = 1 }\nprint(t.end, t[\"end\"])",
            "local { end as finish } = { [\"end\"] = 1 }",
            "local t = {}\nfunction t.end() end\nt.end()",
            "print(type(1))\nlocal type = 2\nprint(type)",
        ] {
            assert!(Parser::new(src).parse_program().is_ok(), "{src}");
        }
    }

    #[test]
    fn test_defer_takes_a_call_or_a_block() {
        for src in [
            "defer f()",
            "defer a.b:c(1)",
            "defer a?.b(1)",
            "defer a?:b()",
            "defer f { x = 1 }",
            "defer (function() end)()",
            "defer do f() end",
            "defer { f() }",
            "defer do { f() }",
            "defer do for i = 1, 2 do break end end",
            "defer do while true do if x then continue end end end",
            "defer do local g = function() return 1 end end",
            "local t = { defer = 1 }\nt.defer = 2",
        ] {
            let parsed = Parser::new(src).parse_program();
            assert!(parsed.is_ok(), "{src}: {parsed:?}");
        }
        for src in [
            "defer x",
            "defer 1 + f()",
            "defer (f())",
            "defer a?.b",
            "defer x = 1",
            "defer if a then f() else g()",
            "defer match a { case 1: f() default: g() }",
        ] {
            let err = Parser::new(src).parse_program().unwrap_err();
            assert!(
                err.contains("'defer' must be followed by a function call"),
                "{src}: {err}"
            );
        }
        for (src, word) in [
            ("defer do\n return end", "return"),
            ("defer do\n if x then return 1 end end", "return"),
            ("for i = 1, 2 do defer {\n break } end", "break"),
            ("while x do defer do\n do continue end end end", "continue"),
        ] {
            let err = Parser::new(src).parse_program().unwrap_err();
            let want = format!("[line 2] '{word}' cannot leave a 'defer' block");
            assert!(err.contains(&want), "{src}: {err}");
        }
    }

    #[test]
    fn test_future_keywords_are_not_names() {
        for word in FUTURE_KEYWORDS {
            for src in [
                format!("local {word} = 1"),
                format!("local a, {word} = 1, 2"),
                format!("print({word})"),
                format!("{word} = 1"),
                format!("function f({word}) end"),
                format!("local f = function(a, {word}) end"),
                format!("for {word} = 1, 2 do end"),
                format!("for k, {word} in pairs({{}}) do end"),
                format!("local function {word}() end"),
                format!("function {word}() end"),
                format!("function {word}.x() end"),
                format!("local {{ {word} }} = t"),
                format!("local {{ a as {word} }} = t"),
                format!("enum {word} {{ A }}"),
                format!("struct {word} {{ x: number }}"),
                format!("match v {{ case {word}: print(1) }}"),
                format!("match v {{ case Some({word}): print(1) }}"),
            ] {
                let err = Parser::new(&src).parse_program().unwrap_err();
                assert!(
                    err.contains(&format!("'{word}' is reserved for future use")),
                    "{src}: {err}"
                );
            }
            // Fields, keys, methods and renamed destructuring may use them.
            for src in [
                format!("local t = {{ {word} = 1 }}\nprint(t.{word}, t[\"{word}\"])"),
                format!("local t = {{}}\nt.{word} = 1\nt.{word} += 1"),
                format!("local t = {{}}\nfunction t.{word}() end\nfunction t:{word}() end"),
                format!("local t = {{}}\nt:{word}()\nprint(t?.{word}, t?:{word}())"),
                format!("local {{ {word} as w }} = {{ {word} = 1 }}"),
                format!("struct P {{ {word}: number }}"),
            ] {
                let res = Parser::new(&src).parse_program();
                assert!(res.is_ok(), "{src}: {res:?}");
            }
        }
        assert!(
            Parser::new("print(coroutine.yield, task.defer)")
                .parse_program()
                .is_ok()
        );
    }

    #[test]
    fn test_keywords_name_methods() {
        for src in [
            "local t = {}\nfunction t:end() return 1 end\nprint(t:end())",
            "local t = {}\nfunction t:for() end\nt:for()\nprint(t?:while())",
            "match 1 {\ncase x: if (x) then print(x) end\n}",
            "local t = {}\nlocal f = function(): nil end",
        ] {
            let res = Parser::new(src).parse_program();
            assert!(res.is_ok(), "{src}: {res:?}");
        }
    }

    #[test]
    fn parse_program_produces_real_spans() {
        let mut parser = Parser::new("local x = 42");
        let (program, pool) = parser.parse_program().expect("parse ok");
        let span = pool.get_or_dummy(program[0].node_id());
        assert_eq!(span.start.line, 1);
        assert_eq!(span.start.column, 1);
    }

    #[test]
    fn test_parse_error_diagnostic() {
        let err = ParseError::with_hint(10, 5, "unexpected identifier", "consider adding a comma");
        let diag = err.format_diagnostic(Some("local a b = 1, 2"));
        assert!(diag.contains("[line 10:5] unexpected identifier"));
        assert!(diag.contains("consider adding a comma"));
    }

    #[test]
    fn parses_attributes_in_all_forms_and_attaches_to_statements() {
        let source = "\
@inline
@deprecated(\"use fast_add\")
function add(a: int, b: int): int
    return a + b
end

@[pure, allow(unused)]
#[tag(priority = 1, enabled = true)]
[lint.allow(shadow)]
local helper = 42
";
        let mut parser = Parser::new(source);
        let (program, _spans) = parser.parse_program().expect("failed to parse attributes");
        let attrs = parser.attribute_pool();
        assert_eq!(program.len(), 2);

        let fn_attrs = attrs.get(program[0].node_id());
        assert_eq!(fn_attrs.len(), 2);
        assert_eq!(fn_attrs[0].name, "inline");
        assert!(fn_attrs[0].args.is_empty());
        assert_eq!(fn_attrs[1].name, "deprecated");
        assert_eq!(fn_attrs[1].first_string_arg(), Some("use fast_add"));

        let local_attrs = attrs.get(program[1].node_id());
        assert_eq!(local_attrs.len(), 4);
        assert_eq!(local_attrs[0].name, "pure");
        assert_eq!(local_attrs[1].name, "allow");
        assert!(local_attrs[1].has_ident_arg("unused"));
        assert_eq!(local_attrs[2].name, "tag");
        assert_eq!(
            local_attrs[2].args,
            vec![
                AttributeArg::Named {
                    key: "priority".to_string(),
                    value: Literal::Int(1.into()),
                },
                AttributeArg::Named {
                    key: "enabled".to_string(),
                    value: Literal::Bool(true),
                },
            ]
        );
        assert_eq!(local_attrs[3].name, "lint.allow");

        let printed = pretty_print_stmt_with_attributes(&program[0], attrs, 0);
        assert!(printed.starts_with("@inline\n@deprecated(\"use fast_add\")\nfunction add"));
    }

    #[test]
    fn rejects_dangling_attribute_without_statement() {
        let mut p1 = Parser::new("@inline");
        assert!(p1.parse_program().is_err());

        let mut p2 = Parser::new("function f()\n  @inline\nend");
        assert!(p2.parse_program().is_err());
    }

    #[test]
    fn parse_program_with_recovery_reports_multiple_errors_and_recovers() {
        let source = "\
local = 1
local ok = 10
if ok > 5
    local inner = ok
end
function good(x)
    local = 2
    return x + 1
end
local after = good(ok)
end
";
        let mut parser = Parser::new(source);
        let (stmts, _spans, _attrs, errors) = parser.parse_program_with_recovery();
        // Should report: (1) `local = 1`, (2) missing `then` on `if ok > 5`,
        // (3) `local = 2` inside `good`, (4) stray top-level `end`.
        assert!(
            errors.len() >= 4,
            "expected >= 4 recovered errors, got: {:?}",
            errors
        );
        // Should still recover `local ok = 10`, `if`, `function good`, and `local after`.
        let names: Vec<&str> = stmts
            .iter()
            .filter_map(|s| match s {
                Stmt::Local { name, .. } => Some(name.as_str()),
                Stmt::Function { name: Some(n), .. } => Some(n.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["ok", "good", "after"]);
    }

    #[test]
    fn parser_precedence_cite_stray_hex_for_and_match_hardening() {
        // Right-associative `^` and `..`, plus unary below `^`.
        let src = "local a = 2 ^ 3 ^ 2\nlocal b = -2 ^ 2\nlocal c = \"x\" .. \"y\" .. \"z\"";
        let mut p = Parser::new(src);
        let (stmts, _) = p.parse_program().expect("precedence parses");
        assert_eq!(stmts.len(), 3);
        match &stmts[0] {
            Stmt::Local {
                initializer:
                    Some(Expr::Binary {
                        op: BinOp::Pow,
                        right,
                        ..
                    }),
                ..
            } => assert!(matches!(**right, Expr::Binary { op: BinOp::Pow, .. })),
            other => panic!("expected right-assoc pow, got {:?}", other),
        }
        match &stmts[1] {
            Stmt::Local {
                initializer:
                    Some(Expr::Unary {
                        op: UnOp::Neg,
                        expr,
                        ..
                    }),
                ..
            } => assert!(matches!(**expr, Expr::Binary { op: BinOp::Pow, .. })),
            other => panic!("expected -(2^2), got {:?}", other),
        }
        match &stmts[2] {
            Stmt::Local {
                initializer:
                    Some(Expr::Binary {
                        op: BinOp::Concat,
                        right,
                        ..
                    }),
                ..
            } => assert!(matches!(
                **right,
                Expr::Binary {
                    op: BinOp::Concat,
                    ..
                }
            )),
            other => panic!("expected right-assoc concat, got {:?}", other),
        }

        // `t[cite]` is normal indexing, not swallowed by a parser hack.
        let mut p = Parser::new("local v = t[cite]");
        let (stmts, _) = p.parse_program().expect("t[cite] parses");
        assert!(matches!(
            &stmts[0],
            Stmt::Local {
                initializer: Some(Expr::Index { .. }),
                ..
            }
        ));

        // Stray top-level block terminators are rejected.
        for bad in ["end", "local x = 1\nend", "else", "elseif", "until"] {
            let mut p = Parser::new(bad);
            assert!(p.parse_program().is_err(), "expected error for {:?}", bad);
        }

        // Hex literal followed by `..` concat operator.
        let mut p = Parser::new("local s = 0x1..0x2");
        let (stmts, _) = p.parse_program().expect("0x1..0x2 parses");
        assert!(matches!(
            &stmts[0],
            Stmt::Local {
                initializer: Some(Expr::Binary {
                    op: BinOp::Concat,
                    ..
                }),
                ..
            }
        ));

        // Generic `for` with 3+ variables.
        let mut p = Parser::new("for a, b, c in iter() do print(a, b, c) end");
        let (stmts, _) = p.parse_program().expect("3-var generic for parses");
        match &stmts[0] {
            Stmt::For { vars, .. } => assert_eq!(vars, &["a", "b", "c"]),
            other => panic!("expected generic for, got {:?}", other),
        }

        // Match wildcard `_`, colons inside case bodies, and Paren/Interp in guards.
        let match_src = "\
enum Pair
    Mk(a, b)
end
match Pair.Mk(1, 2)
    case Pair.Mk(_, _):
        local n: int = obj:method()
        print(n)
    case Pair.Mk(x, y) if (f(x)) > 0 and `{y}` == \"2\":
        print(x)
    case _:
        print(0)
end
";
        let mut p = Parser::new(match_src);
        let (stmts, _) = p.parse_program().expect("match cases parse");
        assert_eq!(stmts.len(), 2);
    }

    /// The (name, field it reads, type, has a default) of each local that
    /// follows the hidden one and the `nil` check of a destructuring.
    fn destructured(source: &str) -> Vec<(String, String, Option<String>, bool)> {
        let mut parser = Parser::new(source);
        let (stmts, _) = parser.parse_program().expect("destructuring parses");
        match &stmts[0] {
            Stmt::Local { name, .. } => assert!(name.starts_with("__destructure_")),
            other => panic!("expected the hidden local, got {:?}", other),
        }
        assert!(matches!(stmts[1], Stmt::If { .. }), "the nil check");
        stmts[2..]
            .iter()
            .map(|stmt| match stmt {
                Stmt::Local {
                    name,
                    type_name,
                    initializer: Some(init),
                    ..
                } => {
                    let (member, has_default) = match init {
                        Expr::Binary {
                            left,
                            op: crate::ast::op::BinOp::Coalesce,
                            ..
                        } => (&**left, true),
                        other => (other, false),
                    };
                    let Expr::Member { object, field, .. } = member else {
                        panic!("expected a field read, got {:?}", member)
                    };
                    assert!(matches!(
                        &**object,
                        Expr::Variable { name, .. } if name.starts_with("__destructure_")
                    ));
                    (name.clone(), field.clone(), type_name.clone(), has_default)
                }
                other => panic!("expected a local, got {:?}", other),
            })
            .collect()
    }

    fn parse_error(source: &str) -> String {
        Parser::new(source)
            .parse_program()
            .expect_err("expected a syntax error")
    }

    #[test]
    fn destructuring_expands_into_locals() {
        let got = destructured("local { x, y } = point");
        assert_eq!(
            got,
            vec![
                ("x".into(), "x".into(), None, false),
                ("y".into(), "y".into(), None, false),
            ]
        );
    }

    #[test]
    fn destructuring_renames_types_and_defaults() {
        let got = destructured(
            "const { x as px, y: number, port = 8080, z as pz: string = \"a\", } = opts",
        );
        assert_eq!(
            got,
            vec![
                ("px".into(), "x".into(), None, false),
                ("y".into(), "y".into(), Some("number".into()), false),
                ("port".into(), "port".into(), None, true),
                ("pz".into(), "z".into(), Some("string".into()), true),
            ]
        );
    }

    #[test]
    fn destructuring_keeps_as_and_keywords_usable() {
        // `as` is only special after a name inside a pattern.
        let got = destructured("local { as, end as e } = t");
        assert_eq!(
            got,
            vec![
                ("as".into(), "as".into(), None, false),
                ("e".into(), "end".into(), None, false),
            ]
        );
        let mut parser = Parser::new("local as = 1\nprint(as)");
        assert!(parser.parse_program().is_ok());
    }

    #[test]
    fn destructuring_works_in_blocks_and_match_cases() {
        let src = "\
if true then
    local { a } = t
    print(a)
end
match v
    case 1:
        local { b } = t
        print(b)
    default:
        local { c } = t
        print(c)
end
local function f()
    local { d } = t
    return d
end";
        let mut parser = Parser::new(src);
        let (stmts, _) = parser.parse_program().expect("parses");
        assert_eq!(stmts.len(), 3);
        let Stmt::If { data, .. } = &stmts[0] else {
            panic!("expected an if")
        };
        // hidden local, nil check, `a`, print
        assert_eq!(data.then_branch.len(), 4);
        let Stmt::Function { body, .. } = &stmts[2] else {
            panic!("expected a function")
        };
        assert_eq!(body.len(), 4);
    }

    #[test]
    fn destructuring_does_not_change_other_braces() {
        let mut parser =
            Parser::new("local t = { a = 1 }\nlocal function f() return { 1 } end\nprint(t)");
        let (stmts, _) = parser.parse_program().expect("parses");
        assert_eq!(stmts.len(), 3);
    }

    #[test]
    fn destructured_parameters_expand_into_the_body() {
        let mut parser = Parser::new(
            "local function f(a, { x, y as why = 1 }, ...)\n    return x\nend\nlocal g = function({ z }) return z end",
        );
        let (stmts, _) = parser.parse_program().expect("parses");
        let Stmt::Function { params, body, .. } = &stmts[0] else {
            panic!("expected a function")
        };
        assert_eq!(params.len(), 4 - 1);
        assert_eq!(params[0].name, "a");
        assert!(params[1].name.starts_with("__destructure_"));
        assert!(params[2].variadic);
        // nil check, x, why, then the written body
        assert_eq!(body.len(), 4);
        assert!(matches!(body[0], Stmt::If { .. }));
        assert!(matches!(&body[1], Stmt::Local { name, .. } if name == "x"));
        assert!(matches!(&body[2], Stmt::Local { name, .. } if name == "why"));
        assert!(matches!(body[3], Stmt::Return { .. }));
        let Stmt::Local {
            initializer: Some(Expr::Function { params, body, .. }),
            ..
        } = &stmts[1]
        else {
            panic!("expected a function value")
        };
        assert!(params[0].name.starts_with("__destructure_"));
        assert_eq!(body.len(), 3);
    }

    #[test]
    fn destructured_loop_variables_expand_into_the_body() {
        let mut parser = Parser::new(
            "for _, { x, y } in ipairs(t) do print(x, y) end\nfor { a }, k in f do end\nfor i = 1, 2 do end",
        );
        let (stmts, _) = parser.parse_program().expect("parses");
        let Stmt::For { vars, body, .. } = &stmts[0] else {
            panic!("expected a for")
        };
        assert_eq!(vars.len(), 2);
        assert_eq!(vars[0], "_");
        assert!(vars[1].starts_with("__destructure_"));
        assert_eq!(body.len(), 4);
        let Stmt::For { vars, body, .. } = &stmts[1] else {
            panic!("expected a for")
        };
        assert!(vars[0].starts_with("__destructure_"));
        assert_eq!(vars[1], "k");
        assert_eq!(body.len(), 2);
        assert!(matches!(stmts[2], Stmt::NumericFor { .. }));
    }

    #[test]
    fn destructured_parameters_and_loops_reject_what_declarations_reject() {
        assert!(parse_error("function f({ a, { b } }) end").contains("nested"));
        assert!(parse_error("function f({}) end").contains("at least one name"));
        assert!(parse_error("function f({ a, a }) end").contains("declared twice"));
        assert!(parse_error("for _, { a, [b] } in t do end").contains("nested"));
    }

    #[test]
    fn destructuring_errors() {
        assert!(parse_error("local { a, { b } } = t").contains("nested"));
        assert!(parse_error("local { a, [b] } = t").contains("nested"));
        assert!(parse_error("local {} = t").contains("at least one name"));
        assert!(parse_error("local { a }").contains("needs a value"));
        assert!(parse_error("local { a } = t, u").contains("exactly one value"));
        assert!(parse_error("local { a, a } = t").contains("declared twice"));
        assert!(parse_error("local { a as b, b } = t").contains("declared twice"));
    }

    #[test]
    fn parses_if_and_match_expressions() {
        let src = "local a = if x then 1 elseif y then 2 else 3\n\
                   local b = match v { case 1: \"one\", default: \"?\" }\n\
                   local c = f(if x then 1 else 2, match v { default: 0 })\n\
                   local d = `{if x then 1 else 2}`\n\
                   local match = 1\nreturn match + 1";
        let (stmts, _) = Parser::new(src).parse_program().expect("expressions parse");
        assert_eq!(stmts.len(), 6);
        for stmt in &stmts[..2] {
            let Stmt::Local {
                initializer: Some(Expr::Call { callee, .. }),
                ..
            } = stmt
            else {
                panic!("expected a call on the spot, got {stmt:?}");
            };
            assert!(matches!(**callee, Expr::Function { .. }));
        }
    }

    fn optional_chain_receiver(source: &str) -> Expr {
        let (stmts, _) = Parser::new(source).parse_program().expect("parses");
        match &stmts[0] {
            Stmt::Local {
                initializer: Some(expr),
                ..
            } => expr.clone(),
            other => panic!("expected a local, got {:?}", other),
        }
    }

    #[test]
    fn optional_chains_parse_and_cover_the_rest_of_the_chain() {
        for source in [
            "local v = a?.b",
            "local v = a?.b.c",
            "local v = a?.[k]",
            "local v = a?:m(1, 2)",
            "local v = a?.b?.c",
            "local v = a.b?.c.d(1)[2]",
            "local v = a?.b ?? 1",
        ] {
            let expr = optional_chain_receiver(source);
            let chain = match expr {
                Expr::Binary { left, .. } => *left,
                other => other,
            };
            assert!(chain.is_optional_chain(), "{source}: {chain:?}");
        }
        // A plain chain is untouched.
        assert!(!optional_chain_receiver("local v = a.b.c").is_optional_chain());
    }

    #[test]
    fn optional_chain_evaluates_the_receiver_once_outside_the_guard() {
        let Expr::Call { callee, args, .. } = optional_chain_receiver("local v = f()?.b.c") else {
            panic!("expected a call on the spot");
        };
        assert_eq!(args.len(), 1);
        assert!(matches!(args[0], Expr::Paren { .. }), "{:?}", args[0]);
        let Expr::Function { params, body, .. } = *callee else {
            panic!("expected a function");
        };
        assert_eq!(params.len(), 1);
        assert!(matches!(body[0], Stmt::If { .. }));
        assert!(matches!(body[1], Stmt::Return { .. }));
    }

    #[test]
    fn optional_chain_cannot_be_assigned_to() {
        for source in [
            "a?.b = 1",
            "a?.[k] = 1",
            "a?.b.c = 1",
            "a?.b += 1",
            "a?.b++",
            "a?.b, c = 1, 2",
        ] {
            let err = parse_error(source);
            assert!(err.contains("'?.'"), "{source}: {err}");
        }
    }

    #[test]
    fn optional_chain_rejects_call_and_bare_question() {
        assert!(parse_error("local v = a?.(1)").contains("'?.'"));
        parse_error("local v = a?[1]");
        let err = parse_error("local function f(a) return a?[1] end");
        assert!(err.contains("'?.['"), "{err}");
    }

    /// The expression `f` returns in `local function f(...) return <src> end`.
    fn returned(src: &str) -> String {
        let source = format!("local function f(...) return {src} end");
        let (stmts, _) = Parser::new(&source).parse_program().expect("parses");
        let Stmt::Function { body, .. } = &stmts[0] else {
            panic!("expected a function");
        };
        let Stmt::Return { values, .. } = &body[0] else {
            panic!("expected a return");
        };
        to_sexpr(&values[0])
    }

    #[test]
    fn question_mark_binds_like_a_call() {
        for (short, long) in [
            ("a?", "(a?)"),
            ("-a?", "-(a?)"),
            ("a? + b?", "(a?) + (b?)"),
            ("a ^ b?", "a ^ (b?)"),
            ("a.b[c]:d(e)?", "((a.b[c]):d(e)?)"),
            ("a? ?? b", "(a?) ?? b"),
            ("a??b", "a ?? b"),
            ("a?..b", "(a?) .. b"),
        ] {
            assert_eq!(returned(short), returned(long), "{short}");
        }
        assert_eq!(returned("a?"), "(try a)");
        // Older uses of `?` do not become one.
        for src in ["a?.b", "a?.[1]", "a?:b(1)", "a ?? b", "a?.b?.c"] {
            assert!(!returned(src).contains("(try "), "{src}");
        }
        Parser::new("local function f(a: number?, b: {string}?): number? a ??= 1 return a end")
            .parse_program()
            .expect("optional types still parse");
    }

    #[test]
    fn question_mark_ends_its_chain() {
        for after in ["[1]", "(1)", " ?", " .b", " ?.b"] {
            let err = parse_error(&format!("local function f(a) return a?{after} end"));
            assert!(err.contains("(value?)") || after == " .b", "{after}: {err}");
        }
        assert_eq!(returned("(a?).b"), "(a?).b");
        parse_error("local function f(a) a? = 1 end");
        parse_error("local function f(a) a? += 1 end");
    }

    #[test]
    fn question_mark_needs_a_function_to_return_from() {
        for source in [
            "local x = f()?",
            "f()?",
            "local x = if a then f()? else 1",
            "print(`{f()?}`)",
            "local function f() end\nlocal x = f()?",
        ] {
            let err = parse_error(source);
            assert!(err.contains("inside one"), "{source}: {err}");
        }
        let err = parse_error("local function f() struct S { a = g()? } end");
        assert!(err.contains("struct field"), "{err}");
        let err = parse_error("local function f() defer do g()? end end");
        assert!(err.contains("cannot leave a 'defer' block"), "{err}");
        let err = parse_error("local function f(a) defer a?.close(g()?) end");
        assert!(err.contains("deferred optional chain"), "{err}");
        for source in [
            "local function f(a) defer a.close(g()?) defer (g()?)?.close() end",
            "local function f() defer { print(function() return g()? end) } end",
            "local g = function() f()? end",
            "function T:m() return `{f()?}` end",
            "local function f({ a = g()? }) end",
            "local function f() struct S { a = function() return g()? end } end",
        ] {
            if let Err(err) = Parser::new(source).parse_program() {
                panic!("{source}: {err}");
            }
        }
    }

    #[test]
    fn question_mark_before_the_colon_of_a_case() {
        let source = "local function f(n, r) match n { case 1 if r?: g(n) default: h() } end";
        let (stmts, _) = Parser::new(source).parse_program().expect("parses");
        let Stmt::Function { body, .. } = &stmts[0] else {
            panic!("expected a function");
        };
        assert!(crate::ast::visitor::returns_through_try(body));
    }

    #[test]
    fn if_expression_needs_else() {
        let err = Parser::new("local a = if x then 1")
            .parse_program()
            .expect_err("an else is required");
        assert!(err.contains("else"), "{err}");
    }

    #[test]
    fn if_expression_with_literal_condition_folds() {
        let (stmts, _) = Parser::new(
            "local a = if true then 1 else 2\nlocal b = if nil then 1 elseif false then 2 else 3",
        )
        .parse_program()
        .expect("parses");
        for stmt in &stmts {
            assert!(
                matches!(
                    stmt,
                    Stmt::Local {
                        initializer: Some(Expr::Literal { .. }),
                        ..
                    }
                ),
                "{stmt:?}"
            );
        }
    }

    #[test]
    fn struct_declaration_lowers_to_a_local_and_records_its_fields() {
        let src = "struct P {\n    x: number,\n    y: number = 0,\n    label: string?,\n    tags: {string} | nil\n}";
        let mut parser = Parser::new(src);
        let (program, _) = parser.parse_program().expect("struct parses");
        let pool = parser.take_match_pool();
        assert_eq!(program.len(), 1);
        let Stmt::Local {
            name,
            is_const: true,
            initializer: Some(Expr::Call { args, .. }),
            id,
            ..
        } = &program[0]
        else {
            panic!(
                "expected a const local holding a call, got {:?}",
                program[0]
            );
        };
        assert_eq!(name, "P");
        // One thunk, for the one field that has a default.
        assert_eq!(args.len(), 1);
        let decl = pool.get_struct(*id).expect("the declaration is recorded");
        assert!(!decl.exported);
        let fields: Vec<(&str, bool, bool)> = decl
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.is_required(), f.has_default))
            .collect();
        assert_eq!(
            fields,
            vec![
                ("x", true, false),
                ("y", false, true),
                ("label", false, false),
                ("tags", false, false),
            ]
        );
        assert_eq!(decl.fields[0].ty.as_deref(), Some("number"));
        assert_eq!(decl.fields[0].span.start.line, 2);
        assert_eq!(decl.name_span.start.line, 1);
    }

    #[test]
    fn export_struct_is_exported_and_only_allowed_at_the_top_level() {
        let mut parser = Parser::new("export struct P { x: number }");
        let (program, _) = parser.parse_program().expect("export struct parses");
        let pool = parser.take_match_pool();
        assert!(
            pool.get_struct(program[0].node_id())
                .expect("recorded")
                .exported
        );
        let err = Parser::new("do\n  export struct P { x: number }\nend")
            .parse_program()
            .unwrap_err();
        assert!(err.contains("only allowed at the top level"), "{err}");
    }

    #[test]
    fn struct_declarations_reject_bad_fields() {
        for (src, message) in [
            (
                "struct P { x: number, x: string }",
                "declares the field 'x' twice",
            ),
            ("struct P { new: number }", "reserved"),
            ("struct P { is: number }", "reserved"),
            ("struct P { __index: number }", "reserved"),
            ("struct P { x: number y: number }", "expected ',' or '}'"),
            ("struct P { x: }", "expected a type"),
        ] {
            let err = Parser::new(src).parse_program().unwrap_err();
            assert!(err.contains(message), "{src}: {err}");
        }
    }

    #[test]
    fn struct_fields_may_be_called_like_keywords() {
        let src =
            "struct Range {\n    start: number,\n    end: number,\n    type: string = \"r\",\n}";
        let mut parser = Parser::new(src);
        let (program, _) = parser.parse_program().expect("keyword fields parse");
        let pool = parser.take_match_pool();
        let decl = pool.get_struct(program[0].node_id()).expect("recorded");
        let names: Vec<&str> = decl.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["start", "end", "type"]);
    }

    #[test]
    fn struct_stays_an_ordinary_name_elsewhere() {
        for src in [
            "local struct = 1\nstruct = struct + 1\nreturn struct",
            "local function f(struct) return struct end",
            "local t = { struct = 1 }\nreturn t.struct",
            "struct(1)",
            "struct.x = 1",
            "struct = {}",
        ] {
            let mut parser = Parser::new(src);
            parser
                .parse_program()
                .unwrap_or_else(|e| panic!("{src}: {e}"));
            assert!(parser.take_match_pool().structs().next().is_none(), "{src}");
        }
    }

    #[test]
    fn a_table_after_an_expression_is_a_call_except_in_block_headers() {
        // `f { ... }` calls `f` with the table.
        let mut parser = Parser::new("local v = Vector { x = 1 }\nbuild { 1, 2 }.n = 3");
        let (program, _) = parser.parse_program().expect("table calls parse");
        let Stmt::Local {
            initializer: Some(Expr::Call { callee, args, .. }),
            ..
        } = &program[0]
        else {
            panic!("expected a call, got {:?}", program[0]);
        };
        assert!(matches!(callee.as_ref(), Expr::Variable { name, .. } if name == "Vector"));
        assert!(matches!(args.as_slice(), [Expr::Table { .. }]));

        // In a header the `{` opens the body, whatever came before it.
        for src in [
            "if ready { run() }",
            "if a.b { run() } elseif c { run() } else { run() }",
            "while f(x) { run() }",
            "for i = 1, n { run() }",
            "for k, v in pairs(t) { run() }",
            "for k, v in items { run() }",
            "match value { case 1: run() }",
            "repeat { run() } until done",
        ] {
            let mut parser = Parser::new(src);
            let (program, _) = parser
                .parse_program()
                .unwrap_or_else(|e| panic!("{src}: {e}"));
            assert_eq!(program.len(), 1, "{src}");
        }

        // Inside parentheses, brackets and tables a table call is allowed
        // again, even in a header.
        let mut parser = Parser::new("if check(Vector { x = 1 }) { run() }");
        let (program, _) = parser.parse_program().expect("nested table call parses");
        let Stmt::If { data, .. } = &program[0] else {
            panic!("expected an if");
        };
        let Expr::Call { args, .. } = &data.condition else {
            panic!("expected a call condition");
        };
        assert!(matches!(&args[0], Expr::Call { .. }));
        assert!(
            Parser::new("if t[f { 1 }] { run() }")
                .parse_program()
                .is_ok()
        );
        // A function body inside a header is a fresh context.
        assert!(
            Parser::new("if run(function() return f { 1 } end) { run() }")
                .parse_program()
                .is_ok()
        );
    }
}
