# Fuzzing

`neyuki fuzz` runs the fixed regression cases of every target.
`neyuki fuzz <target>[,<target>] [--seconds N] [--seed N] [--keep-going]`
fuzzes the targets for a time budget, and `neyuki fuzz <target> --replay <file>`
runs a saved input again. Failing inputs are saved under `fuzz-artifacts/`. The
targets are `file`, `tree`, `vm`, `libs`, `memory` and `diff`.

## `diff`: VM against native

`diff` generates random programs (`fuzz/diff/gen_program.rs`: arithmetic with
int, float and bignum edge values, strings, tables, closures, structs, enums,
`match`, compound assignment, bounded loops, `pcall`; output only through
`print`) and runs each one on the VM and as a native executable built with
`neyuki build --native`. The case fails when stdout or the exit status (failed
or not) differs. The program is then reduced by removing lines while the two
still differ, and saved as `fuzz-artifacts/diff-min-<hash>.nyk` with the two
outputs in `diff-min-<hash>.txt`. The same `--seed` gives the same programs:

```sh
export NEYUKI_RT_LIB=path/to/libnyk_rt.a   # built from crates/nyk_rt
neyuki fuzz diff --seconds 60 --seed 42 --keep-going
neyuki fuzz diff --replay fuzz-artifacts/diff-min-<hash>.nyk
```

It needs clang and the runtime library, like `build --native`; without them
the first case fails with a message saying so. `NEYUKI_FUZZ_DIFF_EDGES=0`
selects the conservative profile: small numbers, no overflow and no failing
operators, for programs the backends are expected to agree on. The smoke test
`cargo test --test fuzz_diff -- --ignored` runs that profile for 20 seconds with
a fixed seed; CI runs it on Linux.
