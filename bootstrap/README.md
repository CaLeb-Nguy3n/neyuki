# The self-hosted compiler

`bootstrap/` holds the Neyuki compiler written in Neyuki. It is a faithful port
of the Rust compiler in `src/`: for the same source it writes the same
bytecode, byte for byte.

## Layout

| Path | Port of |
| --- | --- |
| `lexer.nyk`, `parser/` | `src/lexer`, `src/parser` |
| `ast/` | `src/ast` |
| `parser/case_pattern.nyk` | `src/parser/case_pattern.rs` (the patterns of a `case`) |
| `directives.nyk` | `src/directives.rs` (`--!strict`, `--!nonstrict`, `--!importall`) |
| `diagnostics/` | `src/diagnostics` (diagnostics and the report renderer) |
| `compiler.nyk` | `neyuki compile` (the command line) |
| `compiler/mod.nyk` | `compile_program` in `src/compiler/mod.rs` (the pipeline) |
| `compiler/normalize.nyk` | the AST depth check and normalization |
| `compiler/import_all.nyk` | `--!importall` |
| `compiler/constant_fold.nyk` | the constant folder |
| `compiler/hir.nyk`, `compiler/thir.nyk` | HIR and THIR lowering |
| `compiler/mir/` | MIR lowering, the MIR optimizer and MIR to IR |
| `compiler/ir/` | the IR, its CFG, analyses, optimizer, inliner and bytecode emitter |
| `compiler/proto.nyk` | function prototypes and bytecode serialization |

Not ported yet: the semantic checker, so a program Rust would reject for a type
error or an undefined name still compiles.

## Use

Run from `bootstrap/`:

```bash
neyuki compiler.nyk [-O0|-O1] <file> [out]
```

writes the bytecode for `<file>` to `[out]` (default: `<file>` with a `b`
appended), like `neyuki compile <file> [out]`. The default level is `-O1`.

The source path is stored in the bytecode as the chunk name, so compare the two
compilers' output only for the same path string.

## Bootstrap

- **Stage 1:** the Rust compiler compiles every `.nyk` file here, so
  `compiler.nyk` becomes `compiler.nykb`.
- **Stage 2:** `compiler.nykb` compiles the same files again; `compiler.nyk`
  becomes `compiler_stage2.nykb`.

Every Stage 2 file must equal its Stage 1 file bit for bit. `tests/bootstrap.rs`
checks this with `cargo test --test bootstrap`. It also compiles every script in
`tests/` and `examples/` with both compilers and compares the bytecode, so a
change to the Rust parser or compiler that needs porting here fails the test
suite. Both compilers also compile the programs in `tests/fixtures/sema/`,
some of which they reject, and must agree on the exit status and the report.
By hand, from `bootstrap/`:

```bash
mkdir -p /tmp/stage1/compiler && neyuki compile compiler.nyk /tmp/stage1/compiler.nykb
# ...compile the other modules the same way, keeping the directory layout...
neyuki /tmp/stage1/compiler.nykb compiler.nyk /tmp/compiler_stage2.nykb
cmp /tmp/stage1/compiler.nykb /tmp/compiler_stage2.nykb
```

`require` looks in the entry script's directory first, so the Stage 1
compiler loads its modules from `/tmp/stage1` as bytecode. That directory
must hold no `.nyk` files, because a `.nyk` file wins over a `.nykb` file.

## Tests

`neyuki test` (from `bootstrap/`) runs the tests in `tests/`: ports of the Rust
lexer and parser tests, and tests for the compiler passes.

## Writing code here

- `for k in pairs(t)` gives the keys and `for v in t` the values.
- The Rust compiler gives a function at most 255 registers, so very large
  functions (long `if`/`elseif` chains over instruction kinds) are split into
  helpers.
