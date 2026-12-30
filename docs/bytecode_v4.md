# Neyuki Bytecode Specification

This document specifies `.nykb` files of format 10, the one this version writes (`BYTECODE_VERSION`). The loader also reads formats 6 to 9 (`MIN_SUPPORTED_BYTECODE_VERSION`); they differ only in which instructions they may contain. A test (`documentation_matches_the_format` in `src/bytecode/serialize.rs`) decodes every row of the tables below, so they cannot drift from the implementation.

## 1. File header

A file starts with a 12-byte header, followed by the main prototype:

| Offset | Size | Content |
|:---|:---|:---|
| 0 | 7 | Magic: `neyuki!` in ASCII |
| 7 | 1 | Format version |
| 8 | 4 | CRC-32 (IEEE 802.3, polynomial `0xEDB88320`) of everything after the header, little-endian |

A file with another magic, an unsupported version, a wrong checksum or bytes after the main prototype is rejected.

---

## 2. Serialization

Integers and floats are little-endian: `u8`, `u16`, `u32`, `i16`, `i32`, and `f64` as IEEE 754. A `string` is a `u32` length in bytes followed by that much UTF-8. A `bool` is a `u8`, 0 or 1.

### 2.1 Constants

A constant is a `u8` tag and a value:

| Constant tag | Type | Value |
|:---|:---|:---|
| `0` | nil | none |
| `1` | boolean | `bool` |
| `2` | integer | sign as `u8` (0 negative, 1 zero, 2 positive), `u32` length, magnitude bytes from the lowest |
| `3` | float | `f64` |
| `4` | string | `string` |

### 2.2 Prototypes

Every function, the main chunk included, is a prototype. Its parts follow each other in this order; a list is a `u32` count and its items:

1. Name: `u8` 0 for none, or 1 and a `string`.
2. Source path: `u8` 0 for none, 1 and a `string`, or 2 for the same path as the enclosing prototype.
3. `num_params: u8`, `max_registers: u8`, `is_vararg: bool`.
4. Constants: a list.
5. Instructions: a list (section 4).
6. Child prototypes: a list.
7. Upvalues: a list of `in_stack: bool`, `index: u8` and `name: string`. With `in_stack` the upvalue is register `index` of the enclosing function, otherwise it is upvalue `index` of the enclosing function.
8. Lines: a list of `u32`, one for each instruction, or empty.
9. Local names, for debuggers: a list of `name: string`, `reg: u8`, `from_pc: u32` and `to_pc: u32`.

---

## 3. Register Machine Architecture

Neyuki is a register-based virtual machine:
- Registers `R(0)` through `R(max_registers - 1)` form the local execution window for a call frame.
- `R(0)` through `R(num_params - 1)` hold incoming function arguments.
- Intermediate computation results, table references, and temporary values are addressed by register index.
- Special constant sentinel `MULTRET = 255`: Indicates that an instruction consumes or emits variable length returns up to the dynamic stack top.

---

## 4. Instructions

An instruction is a `u8` tag followed by its operands in the order listed. `R(x)` is a register and jumps are relative to the next instruction. An instruction whose tag is newer than the file's format (55 and up need format 7, 66 and up format 8, 75 and up format 9, 77 and up format 10) is rejected. The immediate and constant forms behave exactly like the general ones, metamethods included.

### 4.1 Data transfer and constants

| Tag | Mnemonic | Operands | Meaning |
|:---|:---|:---|:---|
| `1` | `LoadNil` | `dst: u8` | `R(dst) = nil` |
| `2` | `LoadBool` | `dst: u8, val: u8` | `R(dst) = bool(val)` |
| `3` | `LoadInt` | `dst: u8, val: i32` | `R(dst) = val` (sign-extended 32-bit int) |
| `4` | `LoadK` | `dst: u8, k: u16` | `R(dst) = Constants[k]` |
| `5` | `Move` | `dst: u8, src: u8` | `R(dst) = R(src)` |

### 4.2 Globals and upvalues

| Tag | Mnemonic | Operands | Meaning |
|:---|:---|:---|:---|
| `6` | `GetGlobal` | `dst: u8, name_k: u16` | `R(dst) = Globals[Constants[name_k]]` |
| `7` | `SetGlobal` | `src: u8, name_k: u16` | `Globals[Constants[name_k]] = R(src)` |
| `8` | `GetUpval` | `dst: u8, upval_idx: u8` | `R(dst) = Upvalues[upval_idx]` |
| `9` | `SetUpval` | `src: u8, upval_idx: u8` | `Upvalues[upval_idx] = R(src)` |
| `54` | `CloseUpval` | `reg: u8` | Closes the upvalue open at `R(reg)`, so the next loop iteration gets a fresh variable |

### 4.3 Tables

| Tag | Mnemonic | Operands | Meaning |
|:---|:---|:---|:---|
| `10` | `NewTable` | `dst: u8, array_cap: u8, fields_cap: u8` | `R(dst) = {}`, with room for `array_cap` items and `fields_cap` fields |
| `11` | `GetTable` | `dst: u8, table: u8, key: u8` | `R(dst) = R(table)[R(key)]` |
| `12` | `SetTable` | `table: u8, key: u8, val: u8` | `R(table)[R(key)] = R(val)` |
| `13` | `GetTableK` | `dst: u8, table: u8, key_k: u16` | `R(dst) = R(table)[Constants[key_k]]` |
| `14` | `SetTableK` | `table: u8, key_k: u16, val: u8` | `R(table)[Constants[key_k]] = R(val)` |
| `15` | `AppendArray` | `table: u8, src: u8` | `R(table).push(R(src))` |
| `48` | `SetList` | `table: u8, base: u8, count: u8` | Appends `count` registers `R(base)..` to `R(table)` |
| `53` | `GetImport` | `dst: u8, mod_k: u16, field_k: u16, site: u16` | `R(dst) = Globals[Constants[mod_k]][Constants[field_k]]`, cached at `site` |

### 4.4 Arithmetic and bitwise

| Tag | Mnemonic | Operands | Meaning |
|:---|:---|:---|:---|
| `16` | `Add` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) + R(b)` |
| `17` | `Sub` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) - R(b)` |
| `18` | `Mul` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) * R(b)` |
| `19` | `Div` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) / R(b)` (float division) |
| `20` | `IDiv` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) // R(b)` (integer division) |
| `21` | `Mod` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) % R(b)` |
| `22` | `Pow` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) ^ R(b)` |
| `23` | `BitAnd` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) & R(b)` |
| `24` | `BitOr` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) \| R(b)` |
| `25` | `BitXor` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) ~ R(b)` |
| `26` | `Shl` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) << R(b)` |
| `27` | `Shr` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) >> R(b)` (arithmetic shift) |
| `28` | `Concat` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) .. R(b)` |
| `29` | `Unm` | `dst: u8, src: u8` | `R(dst) = -R(src)` |
| `30` | `Not` | `dst: u8, src: u8` | `R(dst) = not R(src)` |
| `31` | `Len` | `dst: u8, src: u8` | `R(dst) = #R(src)` |
| `32` | `BitNot` | `dst: u8, src: u8` | `R(dst) = ~R(src)` |
| `33` | `Coalesce` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) ?? R(b)` |
| `51` | `LShl` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) <<< R(b)` (logical shift) |
| `52` | `LShr` | `dst: u8, a: u8, b: u8` | `R(dst) = R(a) >>> R(b)` (logical shift) |

### 4.5 Branches and loops

| Tag | Mnemonic | Operands | Meaning |
|:---|:---|:---|:---|
| `34` | `Eq` | `a: u8, b: u8, jump_if_false: i16` | If `R(a) != R(b)` jump `ip += jump_if_false` |
| `35` | `Ne` | `a: u8, b: u8, jump_if_false: i16` | If `R(a) == R(b)` jump `ip += jump_if_false` |
| `36` | `Lt` | `a: u8, b: u8, jump_if_false: i16` | If `!(R(a) < R(b))` jump `ip += jump_if_false` |
| `37` | `Le` | `a: u8, b: u8, jump_if_false: i16` | If `!(R(a) <= R(b))` jump `ip += jump_if_false` |
| `38` | `Gt` | `a: u8, b: u8, jump_if_false: i16` | If `!(R(a) > R(b))` jump `ip += jump_if_false` |
| `39` | `Ge` | `a: u8, b: u8, jump_if_false: i16` | If `!(R(a) >= R(b))` jump `ip += jump_if_false` |
| `40` | `Test` | `reg: u8, jump_if_false: i16` | If `!is_truthy(R(reg))` jump `ip += jump_if_false` |
| `41` | `Jump` | `offset: i16` | Unconditional jump `ip += offset` |
| `46` | `ForPrep` | `base: u8, jump: i16` | Loop init: `R(base) -= R(base+2)`; jump |
| `47` | `ForLoop` | `base: u8, jump: i16` | Loop step: `R(base) += R(base+2)`; test & jump |
| `49` | `TForCall` | `base: u8, retc: u8` | Generic iterator call |
| `50` | `TForLoop` | `base: u8, jump: i16` | Generic loop test & jump |

### 4.6 Calls and closures

| Tag | Mnemonic | Operands | Meaning |
|:---|:---|:---|:---|
| `42` | `Call` | `callee: u8, argc: u8, retc: u8` | Call `R(callee)` with `argc` args, saving `retc` results |
| `43` | `Return` | `base: u8, count: u8` | Return `count` values starting at `R(base)` |
| `44` | `Closure` | `dst: u8, proto_idx: u16` | Create closure from child prototype `proto_idx` |
| `45` | `Vararg` | `dst: u8, count: u8` | Copy `count` vararg values into `R(dst)..` |

### 4.7 Immediate operands (format 7)

| Tag | Mnemonic | Operands | Meaning |
|:---|:---|:---|:---|
| `55` | `AddI` | `dst: u8, a: u8, imm: i16` | `R(dst) = R(a) + imm` |
| `56` | `SubI` | `dst: u8, a: u8, imm: i16` | `R(dst) = R(a) - imm` |
| `57` | `MulI` | `dst: u8, a: u8, imm: i16` | `R(dst) = R(a) * imm` |
| `58` | `ShlI` | `dst: u8, a: u8, imm: u8` | `R(dst) = R(a) << imm` (`imm <= 63`) |
| `59` | `ShrI` | `dst: u8, a: u8, imm: u8` | `R(dst) = R(a) >> imm` (`imm <= 63`) |
| `60` | `EqI` | `a: u8, imm: i16, jump_if_false: i16` | If `R(a) != imm` jump `ip += jump_if_false` |
| `61` | `NeI` | `a: u8, imm: i16, jump_if_false: i16` | If `R(a) == imm` jump `ip += jump_if_false` |
| `62` | `LtI` | `a: u8, imm: i16, jump_if_false: i16` | If `!(R(a) < imm)` jump `ip += jump_if_false` |
| `63` | `LeI` | `a: u8, imm: i16, jump_if_false: i16` | If `!(R(a) <= imm)` jump `ip += jump_if_false` |
| `64` | `GtI` | `a: u8, imm: i16, jump_if_false: i16` | If `!(R(a) > imm)` jump `ip += jump_if_false` |
| `65` | `GeI` | `a: u8, imm: i16, jump_if_false: i16` | If `!(R(a) >= imm)` jump `ip += jump_if_false` |

### 4.8 Constant operands (format 8, and format 9 for `IDivK` and `ModK`)

| Tag | Mnemonic | Operands | Meaning |
|:---|:---|:---|:---|
| `66` | `AddK` | `dst: u8, a: u8, k: u16` | `R(dst) = R(a) + Constants[k]` |
| `67` | `SubK` | `dst: u8, a: u8, k: u16` | `R(dst) = R(a) - Constants[k]` |
| `68` | `MulK` | `dst: u8, a: u8, k: u16` | `R(dst) = R(a) * Constants[k]` |
| `69` | `EqK` | `a: u8, k: u16, jump_if_false: i16` | If not `R(a) == Constants[k]` jump `ip += jump_if_false` |
| `70` | `NeK` | `a: u8, k: u16, jump_if_false: i16` | If not `R(a) ~= Constants[k]` jump `ip += jump_if_false` |
| `71` | `LtK` | `a: u8, k: u16, jump_if_false: i16` | If not `R(a) < Constants[k]` jump `ip += jump_if_false` |
| `72` | `LeK` | `a: u8, k: u16, jump_if_false: i16` | If not `R(a) <= Constants[k]` jump `ip += jump_if_false` |
| `73` | `GtK` | `a: u8, k: u16, jump_if_false: i16` | If not `R(a) > Constants[k]` jump `ip += jump_if_false` |
| `74` | `GeK` | `a: u8, k: u16, jump_if_false: i16` | If not `R(a) >= Constants[k]` jump `ip += jump_if_false` |
| `75` | `IDivK` | `dst: u8, a: u8, k: u16` | `R(dst) = R(a) // Constants[k]` |
| `76` | `ModK` | `dst: u8, a: u8, k: u16` | `R(dst) = R(a) % Constants[k]` |

### 4.9 Deferred calls (format 10)

A block that contains a `defer` starts with `DeferBlock`. Each way out of it runs its deferred calls with a loop of `DeferPop`, `Test`, `Call` and `Jump`. When an error skips that loop, the VM runs the calls while the error unwinds. `neyuki decompile` lists a function with these instructions instead of writing it as source.

| Tag | Mnemonic | Operands | Meaning |
|:---|:---|:---|:---|
| `77` | `DeferBlock` |  | Enters a block with deferred calls |
| `78` | `Defer` | `base: u8, count: u8` | Defers the call of `R(base)` with the arguments after it to the end of the innermost such block. `count` includes the function; `MULTRET` takes everything up to the stack top. Fails if `R(base)` cannot be called |
| `79` | `DeferHold` | `depth: u8, base: u8, count: u8` | Puts `count` registers from `R(base)` (`MULTRET`: up to the stack top) aside for a `return`, in the block `depth` levels out |
| `80` | `DeferPop` | `base: u8` | Takes the newest deferred call of the innermost block: `R(base)` is the function and its arguments follow, up to the stack top. When there is none left, leaves the block: `R(base) = nil`, and the values `DeferHold` put aside follow |

---

## 5. Bytecode Verification

Before execution, prototypes undergo linear verification (`verify_proto`):
1. **Register Bounds**: Every register operand must be strictly less than `max_registers`.
2. **Jump Offsets**: All jump instructions (`Jump`, `Test`, `Eq`...`Ge`, `EqI`...`GeI`, `ForPrep`, `ForLoop`, `TForLoop`) must resolve within the instruction boundaries of the enclosing prototype.
3. **Constant Indexes**: Every `k`, `name_k`, `key_k`, and `mod_k` must be strictly less than the length of `constants`.
4. **Child Prototype References**: Every `Closure` instruction must reference a valid child prototype in `protos`.
5. **Upvalue Indexes**: Every upvalue descriptor must point to a valid register in the parent or upvalue in the parent's upvalues array.
