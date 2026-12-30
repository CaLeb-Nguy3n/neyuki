# Neyuki Benchmark Suite

Deterministic scripting workloads for measuring and validating the Neyuki register VM and native LLVM backend (`neyuki build --native`).

## Workloads

Each script in `benchmarks/workloads/` validates its own deterministic checksum via `assert` and accepts an optional size mode (`default` or `smoke`):

| Workload | Focus |
| :--- | :--- |
| `binary_trees.nyk` | Recursive table allocation and GC stress (Benchmarks Game) |
| `fib.nyk` | Recursive function call and dispatch overhead |
| `nbody.nyk` | N-body orbital simulation with table fields and float math (Benchmarks Game) |
| `sieve.nyk` | Sieve of Eratosthenes: integer loops and dense array indexing |
| `spectral_norm.nyk` | Floating-point numerical loops (Benchmarks Game) |
| `structs.nyk` | Struct construction (named, reordered, defaulted, positional), field reads and writes, nested structs and methods |
| `strings_json.nyk` | String formatting/transforms and `json.encode`/`json.decode` roundtrips |
| `tables_sort.nyk` | Hash table mutations, closures, and `table.sort` |

## Usage

Run the full suite on the VM:

```sh
neyuki run benchmarks/run.nyk
```

Run a fast smoke check (also exercised by `cargo test --test benchmarks_smoke`):

```sh
neyuki run benchmarks/run.nyk --smoke --iters 1 --warmup 0
```

Compare VM and native LLVM builds (requires `clang` and `libnyk_rt.a` via `NEYUKI_RT_LIB` or alongside the `neyuki` binary):

```sh
NEYUKI_RT_LIB=crates/nyk_rt/target/release/libnyk_rt.a \
  neyuki run benchmarks/run.nyk --native
```

Run a single workload directly:

```sh
neyuki run benchmarks/workloads/fib.nyk default
neyuki run benchmarks/workloads/fib.nyk smoke
```

### Runner Flags

- `--smoke`: use fast smoke workload sizes instead of default sizes
- `--filter <substr>`: run only workloads whose name contains `<substr>`
- `--iters <n>`: measured iterations per workload (default `5`)
- `--warmup <n>`: warmup iterations per workload (default `1`)
- `--native`: also compile each workload with `neyuki build --native` and report speedup
- `--neyuki <path>`: path to the `neyuki` executable (defaults to `$NEYUKI_BIN` or `neyuki`)
- `--json`: emit a machine-readable JSON summary
- `--markdown`: emit a Markdown table summary
