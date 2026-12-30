# Neyuki Language Specification (Version 1.0 Freeze Draft)

This document defines the formal grammar, lexical structure, type system, and evaluation semantics of the Neyuki programming language.

## 1. Lexical Grammar

### 1.1 Whitespace and Comments
- Whitespace consists of spaces (`0x20`), tabs (`0x09`), carriage returns (`0x0D`), and newlines (`0x0A`). Whitespace separates tokens and is otherwise ignored except within string literals.
- Single-line comments start with `--` and continue to the end of the line.
- Multi-line comments start with `--[[` and terminate at the matching `]]`.

### 1.2 Identifiers and Keywords
- Identifiers match the regular expression `[a-zA-Z_][a-zA-Z0-9_]*`.
- Keywords. The tokenizer reads these as keywords; none of them can name a variable:
  ```text
  and       break     const     continue  defer     do
  else      elseif    end       false     for       function
  global    if        in        local     nil       not
  or        repeat    return    then      true      until
  while
  ```
- Words reserved for future use. They are names to the tokenizer, but cannot name a variable:
  ```text
  async     await     export    impl      import
  interface trait     yield
  ```
- Contextual words are ordinary names except in one position, so they can name variables too:
  - `type`: at the start of `type Name =` or `type Name<` (a type alias). `type(x)` is the builtin function, and `local type = 1` declares a local.
  - `struct`: at the start of `struct Name {`.
  - `enum`: at the start of `enum Name` followed by a variant list.
  - `match`: at the start of a `match` statement or expression; `case` and `default` only inside one.
  - `as`: after a field name in a destructuring pattern.
  - `export`: before `type`, `struct` or `enum` at the top level of a file. It is also reserved for future use, so it cannot name a variable.
- "Cannot name a variable" covers every place a name is declared or read as a variable: `local`, `const` and `global` declarations, assignment targets, parameters, loop variables, `function name`, `local function name`, the name of an `enum` or `struct`, a destructured field without `as`, and a name bound by a `match` pattern. Using one there is a syntax error that names the word (`'end' is a reserved word and cannot be used as a name`, `'yield' is reserved for future use and cannot be used as a name`).
- Keywords and reserved words stay valid wherever a name is not a variable: as field names after `.` and `?.` (`t.end`, `coroutine.yield`), as method names after `:` and `?:` (`obj:end()`, `function obj:end()`), as table constructor keys (`{ end = 1, yield = 2 }`), as struct field names, and as a destructured field renamed with `as` (`local { end as finish } = t`).
- Any keyword added to the language after 1.0 must be contextual, like `type`, `struct` and `as`: an ordinary name everywhere except the position that introduces it, so no program that ran before stops parsing. The words reserved for future use above are the only exceptions, and they are reserved now for that reason.

### 1.3 Literals
- **Nil**: `nil`
- **Boolean**: `true`, `false`
- **Integer**:
  - Decimal: `0`, `[1-9][0-9_]*`
  - Hexadecimal: `0x[0-9a-fA-F_]+`
  - Binary: `0b[01_]+`
  - Integers have arbitrary precision. Small values fit within signed 64-bit machine words; values outside that range automatically promote to arbitrary-precision BigInt.
- **Float**: Decimal floating-point numbers conforming to standard IEEE 754 64-bit float format (`[0-9]+\.[0-9]+([eE][+-]?[0-9]+)?`).
- **String**:
  - Quoted: `"..."` or `'...'` with standard escape sequences (`\n`, `\r`, `\t`, `\\`, `\"`, `\'`, `\xNN`, `\u{NNNN}`).
  - Multi-line long bracket: `[[...]]`.
  - Interpolated string: `` `text {expr} more text` ``.

---

## 2. Syntax Grammar (EBNF)

```ebnf
Program         ::= StatementList

StatementList   ::= { Statement [ ";" ] }

Statement       ::= BindingStmt
                  | AssignStmt
                  | IncrementStmt
                  | FunctionStmt
                  | IfStmt
                  | ForStmt
                  | WhileStmt
                  | DoStmt
                  | RepeatStmt
                  | MatchStmt
                  | EnumStmt
                  | StructStmt
                  | ReturnStmt
                  | BreakStmt
                  | ContinueStmt
                  | DeferStmt
                  | TypeAliasStmt
                  | ExprStmt

TypeAliasStmt   ::= [ "export" ] "type" IDENTIFIER "=" TypeExpr
                    (* contextual: only when "type" (or "export" "type") is followed by
                       IDENTIFIER and "=". "export" is only allowed at the top level.
                       "type" IDENTIFIER "<" ... is rejected: generics are not supported. *)

BindingStmt     ::= ( "local" | "const" | "global" ) BindingDecl { "," BindingDecl }
BindingDecl     ::= IDENTIFIER [ ":" TypeExpr ] [ "=" Expr ]
                  | "{" PatternField { "," PatternField } [ "," ] "}" "=" Expr
PatternField    ::= NAME [ "as" NAME ] [ ":" TypeExpr ] [ "=" Expr ]
                    (* destructuring: a "{" right after "local", "const" or "global" starts a
                       pattern. Exactly one Expr follows the "=" and the binding list has one
                       pattern only. NAME may be a keyword; "as" is contextual. Nested and
                       array patterns are rejected. Each name is declared as
                       "local name = value.field" ("?? default" when a default is given) after
                       the value is evaluated once into a hidden local; a nil value raises
                       "cannot destructure nil (line N)". *)

AssignStmt      ::= AssignTargetList "=" ExprList
                  | AssignTarget CompoundOp Expr
AssignTargetList::= AssignTarget { "," AssignTarget }
AssignTarget    ::= IDENTIFIER
                  | PrimaryExpr "." IDENTIFIER
                  | PrimaryExpr "[" Expr "]"
CompoundOp      ::= "+=" | "-=" | "*=" | "/=" | "//=" | "%=" | "^="
                  | "..=" | "<<=" | ">>=" | "&=" | "|=" | "??="

IncrementStmt   ::= AssignTarget ( "++" | "--" )

FunctionStmt    ::= [ "const" ] "function" [ IDENTIFIER [ "." IDENTIFIER | ":" IDENTIFIER ] ]
                    "(" [ ParamList ] ")" [ ":" TypeExpr ]
                    ( StatementList "end" | BraceBlock )

BraceBlock      ::= "{" StatementList "}"
                    (* a "{" right after a header (a condition, a loop range, a parameter
                       list or return type, "do", "repeat", "else") opens a block, never a
                       table: no expression or type ends where a table could begin. *)

ParamList       ::= Param { "," Param } [ "," VarargParam ] | VarargParam
Param           ::= IDENTIFIER [ ":" TypeExpr ]
                  | Pattern
VarargParam     ::= "..." [ ":" TypeExpr ]

IfStmt          ::= "if" Expr "then"
                    StatementList
                    { "elseif" Expr "then" StatementList }
                    [ "else" StatementList ]
                    "end"
                  | "if" Expr BraceBlock
                    { "elseif" Expr BraceBlock }
                    [ "else" ( BraceBlock | IfStmt ) ]

ForStmt         ::= "for" IDENTIFIER "=" Expr "," Expr [ "," Expr ] LoopBody
                  | "for" NameList "in" ExprList LoopBody
LoopBody        ::= "do" StatementList "end" | BraceBlock

NameList        ::= LoopName { "," LoopName }
LoopName        ::= IDENTIFIER | Pattern
Pattern         ::= "{" PatternField { "," PatternField } [ "," ] "}"
                    (* in a parameter list or generic "for" only: the parameter or loop
                       variable is a hidden name, and the body starts with the nil check
                       and one local per PatternField, as for a destructuring declaration. *)

WhileStmt       ::= "while" Expr LoopBody

DoStmt          ::= "do" ( StatementList "end" | BraceBlock )

RepeatStmt      ::= "repeat"
                    ( StatementList | BraceBlock )
                    "until" Expr

MatchStmt       ::= "match" Expr
                    ( MatchCases "end" | "{" MatchCases "}" )
MatchCases      ::= { MatchCase } [ MatchDefault ]
MatchCase       ::= "case" Pattern [ "if" Expr ] ":" StatementList
MatchDefault    ::= "default" ":" StatementList
                  | "case" "_" ":" StatementList

Pattern         ::= PrimaryPattern { "|" PrimaryPattern }
                    (* an or-pattern: every alternative binds the same names *)
PrimaryPattern  ::= LiteralPattern
                  | RangePattern
                  | VariablePattern
                  | VariantPattern
                  | StructPattern
                  | WildcardPattern
LiteralPattern  ::= Literal
                    (* the operand is parsed above ".." and "|", so "1 + 1" is one value *)
RangePattern    ::= [ "-" ] NUMBER ".." [ "-" ] NUMBER
                    (* inclusive on both ends, like "for i = a, b"; the start is not
                       greater than the end *)
VariablePattern ::= IDENTIFIER
VariantPattern  ::= [ IDENTIFIER "." ] IDENTIFIER [ "(" [ PatternList ] ")" ]
StructPattern   ::= IDENTIFIER { "." IDENTIFIER } "{" [ FieldPatterns ] "}"
FieldPatterns   ::= FieldPattern { "," FieldPattern } [ "," ] [ ".." ]
FieldPattern    ::= IDENTIFIER [ "=" Pattern ]
WildcardPattern ::= "_"
PatternList     ::= Pattern { "," Pattern }

StructStmt      ::= [ "export" ] "struct" IDENTIFIER "{" [ StructFields ] "}"
                    (* contextual: only when "struct" (or "export" "struct") is followed by
                       IDENTIFIER and "{". "export" is only allowed at the top level. A struct
                       lowers to a local table; see language.md, "Methods and objects". *)
StructFields    ::= StructField { ( "," | ";" ) StructField } [ "," | ";" ]
StructField     ::= IDENTIFIER [ ":" Type ] [ "=" Expr ]

EnumStmt        ::= "enum" IDENTIFIER
                    ( EnumVariants "end" | "{" EnumVariants "}" )
EnumVariants    ::= EnumVariant { "," EnumVariant } [ "," ]
EnumVariant     ::= IDENTIFIER [ "(" EnumFieldList ")" ]
EnumFieldList   ::= IDENTIFIER { "," IDENTIFIER }

ReturnStmt      ::= "return" [ ExprList ]
BreakStmt       ::= "break"
ContinueStmt    ::= "continue"
DeferStmt       ::= "defer" ( CallExpr | "do" StatementList "end" | [ "do" ] BraceBlock )
                    (* CallExpr: an Expr that is a function or method call, with "?." or "?:"
                       steps in it or not. "return", and "break" or "continue" of a loop
                       outside, are errors in the block. *)
ExprStmt        ::= Expr

ExprList        ::= Expr { "," Expr }
```

---

## 3. Expression Grammar and Operator Precedence

Precedence hierarchy from lowest to highest:

| Level | Operators | Associativity | Description |
|:---|:---|:---|:---|
| 1 | `or` | Left | Logical OR |
| 2 | `and` | Left | Logical AND |
| 3 | `??` | Left | Nil-coalescing |
| 4 | `==`, `!=`, `<`, `<=`, `>`, `>=` | Left | Relational comparisons |
| 5 | `\|` | Left | Bitwise OR |
| 6 | `~` | Left | Bitwise XOR |
| 7 | `&` | Left | Bitwise AND |
| 8 | `<<`, `>>`, `<<<`, `>>>` | Left | Bitwise & logical shifts |
| 9 | `..` | Right | String concatenation |
| 10 | `+`, `-` | Left | Addition, subtraction |
| 11 | `*`, `/`, `//`, `%` | Left | Multiplication, division, int division, modulo |
| 12 | `not`, `#`, `-`, `~` | Right (prefix) | Logical NOT, length, unary negation, bitwise NOT |
| 13 | `^` | Right | Exponentiation |
| 14 | Postfix calls, indexing | Left | `()`, `[]`, `.`, `:`, and `{ ... }` (a call with one table, except right after a condition or loop header) |
| 14 | Optional postfix | Left | `?.name`, `?.[expr]` and `?:name(args)`: nil when the receiver is nil, skipping the rest of the postfix chain; the receiver is evaluated once. Not an assignment target. |
| 14 | Try postfix | None | `expr?`: the value of a `Result.Ok`, or a return of the `Result.Err` from the enclosing function. Ends the postfix chain. |

```ebnf
TryExpr         ::= PostfixExpr "?"
                    (* only inside a function body or parameter list; on the same line it is
                       not followed by ".", "[", "(", "?" or "?.". "?." and "?:" NAME "("
                       are optional postfixes, "??" is nil-coalescing. The ":" that ends a
                       "case" is never part of "?:". *)
```

---

## 4. Formal Type System Specification

Neyuki has gradual static types: annotations are optional, checked before a program runs, and erased when it is compiled. The checker catches mistakes; it does not prove their absence. A value can have another type than its annotation says when it comes from `any` or an unannotated value, or when a table is changed through another name with a wider type, since tables are covariant (rule 7). `checktype` and `asserttype` check a value while the program runs.

### 4.1 Type Expressions Syntax
```ebnf
TypeExpr        ::= UnionType
UnionType       ::= PostfixType { "|" PostfixType }
PostfixType     ::= PrimaryType [ "?" ]
PrimaryType     ::= PrimitiveType
                  | ArrayType
                  | RecordType
                  | TableMapType
                  | FunctionType
                  | "(" TypeExpr ")"

PrimitiveType   ::= "any" | "nil" | "void" | "never"
                  | "bool" | "boolean"
                  | "int" | "integer"
                  | "float"
                  | "number"
                  | "string"
                  | "table"
                  | "buffer"
                  | "thread"
                  | IDENTIFIER
                  | IDENTIFIER "." IDENTIFIER   (* qualified: not checked *)

ArrayType       ::= "[" TypeExpr "]"
                  | "{" TypeExpr "}"

RecordType      ::= "{" [ RecordFieldList ] "}"
RecordFieldList ::= RecordField { "," RecordField } [ "," ]
RecordField     ::= IDENTIFIER ":" TypeExpr

TableMapType    ::= "{" "[" TypeExpr "]" ":" TypeExpr "}"

FunctionType    ::= "(" [ ParamTypeList ] ")" "->" TypeExpr
                  | TypeExpr "->" TypeExpr
ParamTypeList   ::= ParamType { "," ParamType }
ParamType       ::= [ IDENTIFIER ":" ] TypeExpr
```

A `TypeAliasStmt` names a type for its scope (blocks scope aliases like locals; forward and recursive references are allowed, a recursive reference is treated as `any`). It is erased before code generation. An `IDENTIFIER` that no alias declares, and any qualified name, is an unchecked named type.

### 4.2 Subtyping and Assignability Rules
1. **Reflexivity**: For any type `T`, `T <: T`.
2. **Top and Bottom**:
   - For all types `T`, `T <: any`.
   - For all types `T`, `never <: T`.
3. **Numeric Hierarchy**:
   - `int <: number`.
   - `float <: number`.
4. **Union Types**:
   - `T <: (U1 | ... | Un)` if exists `k` such that `T <: Uk`.
   - `(T1 | ... | Tn) <: U` if for all `k`, `Tk <: U`.
5. **Optional Types**:
   - `T?` is shorthand for `T | nil`.
6. **Structural Record Types**:
   - Record `R1 = { f1: T1, ..., fn: Tn, ... }` is a subtype of `R2 = { f1: U1, ..., fn: Un }` if for each field `fi` in `R2`, `R1` contains `fi` and `R1.fi <: R2.fi` (depth and width subtyping).
7. **Array and Table Types**:
   - `[T] <: [U]` if `T <: U`. This is convenient but not safe for writes: a `{int}` passed as `{number | string}` can be given a string.
8. **Function Types**:
   - `(A1, ..., An) -> R1 <: (B1, ..., Bn) -> R2` if and only if:
     - For all `i`, `Bi <: Ai` (contravariant parameters).
     - `R1 <: R2` (covariant return type).

---

## 5. Runtime Semantics and Memory Model

### 5.1 Call Stack
- Default recursion limit: 16,384 call frames. Configurable via `NEYUKI_MAX_CALL_DEPTH` environment variable.
- Proper tail calls: Function calls executed in tail position recycle the current frame without allocating a new stack frame.

### 5.2 Garbage Collection
- Managed heap with mark-and-sweep and incremental cycle resolution.
- Tables, closures, buffers, and coroutines participate in automatic reclamation.
- Coroutines dropped without active handles are collected deterministically.

### 5.3 Error Handling
- Exceptions are raised via `error(msg)` or runtime violations (division by zero, assertion failures).
- Protected execution using `try(f, ...)` or `pcall(f, ...)`.
- `Result` is a global enum with the variants `Ok(value)` and `Err(error)`. `expr?` evaluates `expr` once, to one value: for an `Ok` it gives its value, for an `Err` it returns that same value from the enclosing function, running its deferred calls, and for anything else it raises an error. `if` and `match` expressions, optional chains and interpolated strings are not functions of their own here.
- Uncaught exceptions produce structured diagnostics conforming to compiler diagnostics standard `runtime error[E0200]` with file, line, column, source gutter context, and stack backtrace.

### 5.4 Deferred Calls
- `defer f(args)` evaluates `f` and `args`, checks that `f` can be called, and adds the call to the innermost enclosing block. `defer do ... end` adds a call of a function made from the block.
- When control leaves a block, by its end, `return`, `break`, `continue` or an error, its deferred calls run in reverse order. Leaving several blocks at once runs those of the inner ones first. The values of a `return` are evaluated before.
- An error runs the deferred calls of every block between it and the `pcall`, `try`, `xpcall` or coroutine that catches it, or all of them when nothing does, before it is handled or printed. An error in a deferred call replaces the current one; the remaining calls still run.
- A deferred call may yield wherever its block could. `coroutine.close` runs the pending calls of the coroutine, where a yield is an error. Coroutines that are collected or still suspended when the program ends do not run theirs, nor does anything after `os.exit` or an exceeded limit.
- A `return f()` in a block with a deferred call is not a proper tail call.

