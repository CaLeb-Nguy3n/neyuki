#!/usr/bin/env python3
"""Fail if any threaded-interpreter handler dispatches with a real call.

Every handler in src/vm/threaded.rs ends by calling the next handler. Rust
does not guarantee that call becomes a jump; when it does not, the native
stack grows by one frame per executed instruction and long-running scripts
overflow it. This disassembles an unstripped x86_64 release build and
reports, for each function that takes the dispatch table:

  - an indirect call through the table that is not a tail jump, and
  - a direct `call` to another function that (transitively) dispatches.

A dispatch through the table comes in two shapes, depending on the rustc
version: `jmp *(%r8,%rax,8)` with the load folded in, or the load into a
register first, `mov (%r8,%rax,8),%rax`, and later `jmp *%rax` (after the
saved registers are restored). Both are recognised.

Usage: check_tail_calls.py <unstripped neyuki binary> <src/vm/threaded.rs>
"""

import re
import subprocess
import sys

PREFIX = "neyuki::vm::threaded::"
# `call`/`jmp *(%base,%index,8)`: the table load folded into the branch.
TABLE_BRANCH = re.compile(r"\b(call|jmp)\s+\*\(%r\w+,%r\w+,8\)")
# `mov (%base,%index,8),%reg`: the table load into a register.
TABLE_LOAD = re.compile(r"\bmov\s+\(%r\w+,%r\w+,8\),%(\w+)\s*$")
# `call`/`jmp *%reg`: a branch through a register.
REG_BRANCH = re.compile(r"\b(call|jmp)\s+\*%(\w+)\s*$")
# The register an instruction writes: AT&T puts the destination last.
WRITES = re.compile(r"\s%(\w+)\s*$")
DIRECT = re.compile(r"\b(call|jmp)\s+[0-9a-f]+ <(" + re.escape(PREFIX) + r"[^>+]*)>")


def family(reg):
    """Map a register name to its 64-bit register (`eax`, `al` -> `rax`)."""
    m = re.fullmatch(r"(r\d+)[dwb]?", reg)
    if m:
        return m.group(1)
    m = re.fullmatch(r"[re]?([abcd])[xlh]", reg)
    if m:
        return f"r{m.group(1)}x"
    m = re.fullmatch(r"[re]?(si|di|bp|sp)l?", reg)
    if m:
        return f"r{m.group(1)}"
    return reg


def table_branches(lines):
    """Yield (`call` or `jmp`, line) for each branch through the table."""
    loaded = set()
    for l in lines:
        m = TABLE_BRANCH.search(l)
        if m:
            yield m.group(1), l
            continue
        m = REG_BRANCH.search(l)
        if m:
            if family(m.group(2)) in loaded:
                yield m.group(1), l
            if m.group(1) == "call":
                loaded.clear()  # a call may clobber any register
            continue
        m = TABLE_LOAD.search(l)
        if m:
            loaded.add(family(m.group(1)))
            continue
        m = WRITES.search(l)
        if m and not l.split("\t")[-1].startswith(("cmp", "test", "push")):
            loaded.discard(family(m.group(1)))


def main():
    binary, source = sys.argv[1], sys.argv[2]
    asm = subprocess.run(
        ["objdump", "-d", "-C", "--no-show-raw-insn", binary],
        capture_output=True,
        text=True,
        check=True,
    ).stdout

    functions = {}
    current = None
    for line in asm.splitlines():
        header = re.match(r"^[0-9a-f]+ <(.*)>:$", line)
        if header:
            name = header.group(1)
            current = name if name.startswith(PREFIX) else None
            if current:
                functions[current] = []
        elif current:
            functions[current].append(line)

    # Only functions that receive the dispatch table can dispatch; others
    # may call through jump tables of plain function pointers.
    text = open(source).read()
    takes_table = {m.group(1) for m in re.finditer(r"\bfn (\w+)\(([^)]*)\)", text) if "DispatchTbl" in m.group(2)}
    functions = {
        f: lines
        for f, lines in functions.items()
        if f[len(PREFIX):] in takes_table or f[len(PREFIX):].startswith("op_")
    }

    branches = {f: list(table_branches(lines)) for f, lines in functions.items()}
    dispatching = {f for f, found in branches.items() if found}
    changed = True
    while changed:
        changed = False
        for f, lines in functions.items():
            if f in dispatching:
                continue
            for l in lines:
                m = DIRECT.search(l)
                if m and m.group(2) in dispatching:
                    dispatching.add(f)
                    changed = True
                    break

    problems = []
    for f, lines in functions.items():
        for kind, l in branches[f]:
            if kind == "call":
                problems.append(f"{f}: dispatch is a call, not a tail jump: {l.strip()}")
        for l in lines:
            m = DIRECT.search(l)
            if m and m.group(1) == "call" and m.group(2) in dispatching:
                problems.append(f"{f}: calls dispatching {m.group(2)} without a tail call")

    if len(dispatching) < 50:
        print(f"only {len(dispatching)} dispatching handlers found; is the binary stripped?")
        return 1
    for p in problems:
        print(p)
    print(f"{len(dispatching)} dispatching handlers, {len(problems)} non-tail dispatches")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
