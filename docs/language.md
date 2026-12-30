# The Neyuki language

Neyuki is a small scripting language in the Lua family: tables are the one data structure, functions are values, and a script is a list of statements run top to bottom. It adds exact integers of any size, optional type annotations that are checked before a script runs, string interpolation, `??`, compound assignment and `continue`.

This page describes the language. The functions you can call are listed in the [reference](reference/README.md).

## A first script

```lua
local name = os.args()[1] ?? "world"
print(`Hello, {name}!`)

local scores = { ada = 92, yuki = 87, lin = 95 }
local best, bestScore = nil, 0
for player, score in scores do
    if score > bestScore then
        best, bestScore = player, score
    end
end
print(`{best} wins with {bestScore}`)
```

Run it with `neyuki hello.nyk Yuki`.

## Comments

```lua
-- a line comment
--[[ a block comment
     over several lines ]]
--[==[ a block comment that may contain ]] ]==]
```

## Variables

`local` declares a variable visible until the end of the enclosing block. `const` declares one that cannot be reassigned. `global` sets a variable visible to every module. Using a name that was never declared is an error the checker reports before the script runs.

```lua
local count = 0
const limit = 10
global appName = "demo"

local a, b = 1, 2
a, b = b, a -- swap
```

Annotations are optional and checked before running: `local count: number = "x"` is rejected. The types are `nil`, `boolean`, `number` (with `int` and `float`), `string`, `table`, `function`, `buffer`, `thread` and `any`, plus `T?` (T or nil), `A | B`, `{T}` (array of T), `{[K]: V}` (map), `{ name: T }` (record), `(A, B) -> R` (function) and `(A, B)` for several return values.

```lua
local function area(w: number, h: number?): number
    h = h ?? w          -- after this, h is a number
    return w * h
end
```

### Destructuring

`local { x, y } = point` declares a local for each name and reads it from the field of the same name. `const` and `global` work the same way, and `const { ... }` makes every name a constant.

```lua
local { x, y } = point
local { read, write } = require("@neyuki/fs")

local { x as px, y as py } = point        -- rename: the local is px, the field is x
local { port = 8080, host = "::" } = opts -- default: used when the field is nil
local { x: number, y: number } = point    -- optional type per name
local { timeout as t: number = 30 } = opts -- order: field, as name, : type, = default
```

- The value is evaluated once, then each name is read from it in order. A default is used when the field is `nil` (a `false` field is kept), runs only then, and can use the names declared before it in the same pattern.
- If the value is `nil` the declaration fails with `cannot destructure nil (line N)`. A field that is missing is `nil`, as with `t.field`.
- Exactly one value follows the `=`. `as` is only special after a field name inside a pattern; it stays an ordinary name everywhere else. Field names may be keywords.
- A pattern is a flat list of names: nested patterns (`{ a, { b } }`) and array patterns are not supported yet, and the parser says so. Bind the field to a name and destructure that.
- The checker treats each name like `local x = value.x`, so a name takes the field's type when the value's type is known, annotations are checked against it, and unused names and shadowing are reported at the name. Names declared this way keep their own meaning under `--!importall`.

It is a declaration form: the compiler turns it into a hidden local `__destructure_N` holding the value, a `nil` check and one `local` per name, so every backend runs it the same way.

A parameter and the variables of a generic `for` can be patterns too, with the same names, `as`, types and defaults:

```lua
local function area({ w, h = 1 }, { scale as s: number = 1 })
    return w * h * s
end
local add = function({ a }, { b }) return a + b end

for _, { x, y } in ipairs(points) do print(x, y) end
for name, { size = 0 } in pairs(files) do print(name, size) end
```

The parameter (or loop variable) becomes the hidden `__destructure_N`, and the `nil` check and the locals start the function or loop body, so a `nil` argument fails with `cannot destructure nil (line N)`. The names are locals of the body: they are new on every iteration, closures can capture them, and unused names and shadowing are reported at the name. A pattern is also allowed as the first loop variable (`for { x }, i in ...`). Numeric `for` loops take only plain names.

### Type declarations

`type Name = ...` gives a type a name. The name can then be used in any annotation in its scope, and it is checked like the type it stands for:

```lua
type Point = { x: number, y: number }
type Id = number | string
type Tree = { children: {Tree}, label: string }   -- may refer to itself

local p: Point = { x = 1, y = 2 }
local bad: Point = 5                               -- rejected
```

- An alias follows the same scoping as a `local`: one declared inside a block is visible only there and may shadow an outer one. Declaring the same name twice in one scope, or a built-in type name such as `string`, is an error.
- Aliases may be used before their declaration in the same block, and may refer to each other. A reference back to an alias that is still being expanded (a recursive type) is not checked any further.
- The right-hand side may continue on the following lines, either inside `{ }` or after a leading or trailing `|` or `->`.
- Generic aliases (`type Box<T> = ...`) are not supported yet and are a compile error.
- A declaration is erased when the program is compiled: it produces no code and no value.
- A name that no `type` declares, such as `Window` in `self: Window`, is accepted without being checked, unless the file is [strict](#strict-mode).
- A qualified name such as `ui.Event` may be used wherever a type is allowed (`local e: ui.Event`, `{ui.Event}`, `-> ui.Window`). A qualified name is checked against the types the required file exports, and a name it does not export is an error (`E0007`); see [Modules](modules.md#13-exporting-types).
- A `struct` or an `enum` declares a type of its own. `local s: Shape = Shape.Circle(1)` is fine, `local s: Shape = 5` is an error, and so is passing a number to a `Shape` parameter or returning one from a function declared `: Shape`. A table the checker cannot see into is not judged. `export enum` makes the enum a type for importing files (`mod.Shape`).

### Strict mode

By default a typed record is only checked where a value is assigned to it: `p.nmae` on a `p: P` passes the checker and reads `nil`. A file in **strict mode** closes typed records and rejects names that no declaration backs:

```lua
--!strict
type P = { name: string, age: number? }

local p: P = { name = "ann" }
print(p.nmae)       -- E0006: unknown field 'nmae' on P; did you mean 'name'?
p.nmae = "bob"      -- E0006 as well: writes are checked too
print(p.age)        -- fine: an optional field is still a field

local w: Window = nil   -- E0007: unknown type 'Window'
```

- A value whose type was *declared* as a record, directly (`p: { name: string }`) or through any chain of `type` aliases, has exactly the fields its type lists. This covers variables, parameters, and the fields and elements of such values (`b.pos.z`, `b.trail[1].w`). `T?` is checked as `T`.
- Everything else stays loose: a table the checker only inferred from a literal (`local t = { a = 1 }`), `table`, `any`, map types (`{[string]: number}`) and values of unknown type. Method calls (`p:run()`) are not checked, since methods usually live in a metatable.
- A type name must be a built-in, a `type` in scope, or qualified (`ui.Event`, which is not checked since other files are never read). Anything else is an error.
- The errors are ordinary checker errors: they are shown by `neyuki lint` and the language server, and they stop a script from running just like a type mismatch.

Strict mode is set per project and per file. A project turns it on in `neyuki.toml`; the nearest `neyuki.toml` at or above a file decides, and the default is off:

```toml
[check]
strict = true
```

A file overrides the project with a header directive, `--!strict` or `--!nonstrict`.

#### Header directives

`--!name` comments before the first line of code (only blank lines and other comments may precede them) are directives. Each goes on its own line, in any order, or several can share one line separated by commas:

```lua
--!strict
--!importall
```

```lua
--!strict, importall
```

The directives are `importall`, `strict` and `nonstrict`. An unknown directive is an error, and so is `--!strict` together with `--!nonstrict`. After the first line of code `--!` is an ordinary comment.

`type` is only a keyword at the start of a declaration, `type <Name> =` or `export type <Name> =`. Everywhere else it is an ordinary name: `type(x)` is still the builtin, and `local type = 1` means what it always did. `struct`, `enum`, `match`, `case`, `default` and `as` are contextual in the same way.

The other keywords (`and`, `break`, `const`, `continue`, `defer`, `do`, `else`, `elseif`, `end`, `false`, `for`, `function`, `global`, `if`, `in`, `local`, `nil`, `not`, `or`, `repeat`, `return`, `then`, `true`, `until`, `while`) are reserved: they cannot name a variable, parameter or loop variable, and `local end = 1` or `print(end)` is a syntax error saying so. `async`, `await`, `export`, `impl`, `import`, `interface`, `trait` and `yield` are reserved for future use the same way (`local async = 1` is an error), though `export` still starts `export type`, `export struct` and `export enum`. All of them may still be field, method and key names: `t.end`, `coroutine.yield`, `obj:end()`, `function t:await() ... end`, `{ end = 1, yield = 2 }`, and `local { end as finish } = t` in a destructuring pattern, which needs the `as` because the field's name would otherwise become the local's. Keywords added after 1.0 will be contextual, so they never break a working program (see [the specification](spec.md#12-identifiers-and-keywords)).

## Values

- `nil`: the absence of a value. Reading a missing variable field gives `nil`.
- `true` and `false`.
- Numbers: integers are exact at any size (`2 ^ 100` is exact), floats are 64-bit. Integers may be written in decimal, hex (`0xff`) or binary (`0b1010`), with `_` separators (`1_000_000`). `/` always gives a float; `//` (floor division), `%`, `^` with integer operands and the bitwise operators keep integers exact. Integers are capped at about 315,000 digits.
- Strings: immutable UTF-8 text. `#s` is the length in bytes.
- Tables: arrays and maps in one, compared by identity.
- Functions, buffers (`buffer` library) and threads (`coroutine` library).

Only `nil` and `false` count as false in conditions; `0` and `""` are true.

## Strings

```lua
local single = 'it\'s'
local double = "tab\tnewline\n"
local long = [[
raw text, no escapes, may span lines
]]
local message = `{count} items, {count * 2} halves`
```

Escapes in quoted and backtick strings: `\n`, `\t`, `\r`, `\a`, `\b`, `\f`, `\v`, `\\`, `\"`, `\'`, `\ddd` (a decimal character code up to 255), `\xHH`, `\u{1F600}`, `\z` (skips the following whitespace and line breaks) and a backslash at the end of a line (keeps the line break).

`\ddd` and `\xHH` give a character code, not a byte. Strings are UTF-8 text, so a value of 128 or above names that code point and takes the two bytes UTF-8 needs for it: `#"\x89"` is 2, and `"\x89"` is the same string as `"\u{89}"`. Lua stores the single byte `0x89` there, so byte-oriented Lua code does not port across unchanged. `neyuki lint` reports such an escape as `W0006`. Below 128 the two agree, and `\x41` is one byte.

For arbitrary bytes use a `buffer`, which holds bytes rather than text:

```lua
local header = buffer.fromhex("89504e47")   -- the four PNG magic bytes
local one = buffer.create(1)
buffer.writeu8(one, 0, 0x89)
```

Backtick strings interpolate: each `{expression}` is evaluated and converted to text. Write `\{` for a literal brace and `` \` `` for a backtick.

Every string has the `string` library as methods: `("hello"):upper()`, `name:sub(1, 3)`, `line:split(",")`.

## Tables

```lua
local list = { "a", "b", "c" }            -- list[1] == "a"
local point = { x = 3, y = 4 }            -- point.x == 3
local mixed = { 10, 20, label = "pair" }
local headers = { ["content-type"] = "text/plain" }
local byKey = { [true] = "yes", [1.5] = "float key" }

list[#list + 1] = "d"   -- append
point.z = 0             -- add a field
point.x = nil           -- remove a field
```

Arrays start at 1 and `#t` is the length of the array part. Entries may be separated by `,` or `;`, and a trailing separator is allowed.

A function can be called with a table literal without parentheses: `f { x = 1 }` is `f({ x = 1 })`, and `f { 1, 2 }.n` is `f({ 1, 2 }).n`.

## Operators

| Kind | Operators |
| --- | --- |
| Arithmetic | `+` `-` `*` `/` `//` `%` `^` and unary `-` |
| Comparison | `==` `!=` `<` `<=` `>` `>=` |
| Logic | `and` `or` `not` |
| Nil fallback | `??` (the right side only when the left is `nil`) |
| Optional chaining | `?.` `?.[` `?:` (see below) |
| Unwrapping a `Result` | `?` after a value (see [Results and `?`](#results-and-)) |
| Text | `..` (concatenation) `#` (length) |
| Bitwise | `&` `|` `~` (xor, or not when unary) `<<` `>>` (arithmetic) `<<<` `>>>` (logical, 64-bit) |

`and` and `or` return one of their operands, so `x and y or z` works as a conditional expression.

Compound assignment works for every binary operator: `+=`, `-=`, `*=`, `/=`, `//=`, `%=`, `^=`, `..=`, `&=`, `|=`, `<<=`, `>>=` and `??=` (assign only if the target is `nil`). `count++` and `count--` add or subtract one as statements; `--` is a decrement only when it directly follows a name, field or index (`x`, `a.b`, `t[i]`) with no space before it, and the statement ends right there: at the end of the line or file, at `;`, `}` or `end`, or before a comment (`x-- -- note`). Every other `--` begins a comment: at the start of a line, after whitespace, after a value that cannot be assigned (`f()--`, `1--`), and when text follows it, so `x--comment`, `x-- comment` and `x--[[ note ]]` are all `x` plus a comment, and `a = b--c` is `a = b`. If you mean to decrement, write `x--` alone or `x -= 1`; to comment, put a space before the `--`.

### Optional chaining

`a?.b`, `a?.[k]` and `a?:m(args)` read a field, read an index or call a method like `a.b`, `a[k]` and `a:m(args)`, but give `nil` when `a` is `nil` instead of raising an error. The rest of the chain is skipped with it, arguments included:

```lua
local city = user?.address.city        -- nil if user is nil; an error if address is nil
local first = user?.tags?.[1]          -- nil if user or tags is nil
local reply = conn?:send(build())      -- build() does not run when conn is nil
local name = user?.name ?? "anon"
```

Only a `nil` receiver stops the chain, not `false`, and only what follows the `?` is guarded: in `a?.b.c` a nil `b` is still an error, so write `a?.b?.c` to guard both. The receiver is evaluated once. The index form is `?.[k]` (with the dot) and the method form is `?:`, to match `a:m()`; `a?[k]` is not accepted, because a `?` alone [unwraps a `Result`](#results-and-). To call a field, write `a?.f(x)`. A chain gives one value, so only the first value of a final call is kept, and its type is the type of the chain or `nil`.

A chain is not a place to assign to: `a?.b = 1` and `a?.b++` are syntax errors.

It is compiled like an `if` expression, to a branch that gives `nil` when its receiver is `nil`.

## Control flow

```lua
if temperature > 30 then
    print("hot")
elseif temperature < 5 then
    print("cold")
else
    print("mild")
end

while queue:hasWork() do queue:step() end

repeat
    line = io.read()
until line == nil or line == "quit"

for i = 1, 10 do print(i) end         -- 1 to 10
for i = 10, 1, -2 do print(i) end     -- 10, 8, 6, 4, 2

for index, value in { "a", "b" } do print(index, value) end
for key, value in config do print(key, value) end
for word in ("a b c"):gmatch("%a+") do print(word) end
```

### Brace blocks

Any block can also be written in braces instead of `then`/`do` ... `end`. Both spellings mean exactly the same thing and can be mixed freely in one file:

```lua
local function clamp(n, lo, hi) {
    if n < lo {
        return lo
    } elseif n > hi {
        return hi
    } else {
        return n
    }
}

while queue:hasWork() { queue:step() }
for i = 1, 10 { print(i) }
for key, value in config { print(key, value) }
do { local scratch = {} }
repeat { line = io.read() } until line == nil

enum Shape { Circle(r), Square(s) }
match shape {
    case Shape.Circle(r): print("circle")
    default: print("other")
}
```

A braced `if` uses braces for every branch, and `else if` works like `elseif` there. A `{` right after a condition, loop header, parameter list, return type, `do`, `repeat` or `else` always opens a block, never a table, so `if opts ?? {} { ... }` reads as expected. Everywhere else `f { ... }` calls `f` with that table (see [Methods and objects](#methods-and-objects)), and inside parentheses, brackets and tables that holds in a header too: `if check(Vector { x = 1 }) { ... }`.

`neyuki fmt` writes every block in one style. The default is `then`/`do` ... `end`; a `neyuki.toml` can ask for braces, and the nearest one above the file being formatted is used:

```toml
[fmt]
block_style = "braces"   # or "then-end" (the default)
```

`neyuki fmt --block-style braces <path>` (or `then-end`) overrides the manifest, and the language server's formatting follows the same setting. The conversion covers `if`/`elseif`/`else` (`} else if` and `elseif` read the same), `while`, `for`, `do`, `repeat ... until` and every kind of function body. `match` and `enum` braces, tables and record types keep their form, and comments, blank lines and strings are untouched. A file is left in its own style if a conversion could not be proven to keep the program the same.

`for k, v in t` walks any table: the array part in order, then the other keys. With a single variable, `for v in t` gives the values, while `for k in pairs(t)` gives the keys and `for i in ipairs(t)` the indexes. It also accepts an iterator function such as the ones `gmatch`, `fs.lines` and `utf8.codes` return, and `pairs(t)` or `ipairs(t)` as in Lua. `break` leaves a loop and `continue` skips to its next iteration.

## Enums and pattern matching

`enum` declares a set of variants, each with or without fields. A variant with fields is called to make a value; one without is a value itself.

```lua
enum Shape { Circle(r), Rect(w, h), Empty }

local function area(shape)
    match shape {
        case Shape.Circle(r) if r < 0: error(`negative radius {r}`)
        case Shape.Circle(r): return math.pi * r ^ 2
        case Shape.Rect(w, h): return w * h
        case Shape.Empty: return 0
    }
end
print(area(Shape.Rect(2, 3))) --> 6
```

`match` tries its cases from top to bottom and runs the first that fits. A pattern is one of:

- a number, string, `true`, `false` or `nil`, which fits an equal value;
- `Shape.Circle(r)`, which fits that variant and binds its fields by position. A field may also be `_` (ignored) or a literal it has to equal. `Shape.Circle` alone ignores the fields, and `Circle(r)` fits a `Circle` of any enum;
- a name, which fits **any** value and binds it. `case limit:` does not compare with an existing variable `limit`; `case n if n == limit:` does;
- `_`, which fits any value and binds nothing. It is only a pattern of its own inside another pattern or an or-pattern; `case _:` alone is the `default`;
- `1 | 2 | 3`, an **or-pattern**: it fits a value that fits any alternative, and each alternative can be any pattern. Every alternative has to bind the same names, which is a syntax error otherwise: `case Shape.Circle(r) | Shape.Square(r):` is fine, `case Shape.Circle(r) | Shape.Empty:` is not. The name takes its value from the first alternative that fits;
- `1..9`, a **range pattern**: it fits a number from the first to the last, **both included**, like `for i = 1, 9`. Both ends are number literals, which may be negative (`-5..-1`) or floats (`0..0.5`), and the start must not be greater than the end. It never fits a value that is not a number, so `"5"` is not in `1..9`. (`..` outside a pattern is still string concatenation; `case 1..3:` used to compare with `"13"`, and a computed value is written `case 1 + 2:`.) Ranges are for numbers only; there are no string or character ranges;
- `Point { x, y }`, a **struct pattern**: it fits an instance of that struct (`Point.is(value)` is true) and binds the fields it names, `x` to `value.x`. `Point { x = px }` binds the field to another name, and the part after `=` can be any pattern: `Point { x = 0, y }`, `Point { x = 1..9 | 20 }`, `Box { inner = Point { x } }`. Fields the pattern doesn't name are not looked at, so `Point { x }` fits a point with any `y`; a trailing `..` (`Point { x, .. }`) says so and changes nothing. `geometry.Point { x }` names a struct from a module. A plain table is never an instance of a struct, even with the same fields;
- a pattern in a variant field: `Option.Some(1 | 2)`, `Shape.Rect(1..9, h)`, `Wrapper.Of(Point { x })`.

```lua
local function describe(v)
    return match v {
        case 0: "zero"
        case 1 | 2 | 3: "few"
        case 4..99: "some"
        case -9..-1: "negative"
        case Point { x = 0, y = 0 }: "origin"
        case Point { x, y }: `({x}, {y})`
        default: "other"
    }
end
```

`if` after a pattern adds a condition. `default:` (or `case _:`) runs when no case fits, wherever it is written. Without one, a value that fits no case skips the whole `match`, unless a case is a variant pattern: then the `match` raises the error `no case matched value X`, so an enum value nobody handles is never ignored silently. A `match` of only numbers, strings, booleans or `nil` still skips.

### Coverage

`neyuki run`, `neyuki lint` and the language server check the cases of every `match`.

A `match` that names a variant of an enum but not all of them, and has no `default` (or `case _`), is an error, `E0008`, so the script does not run:

```text
error[E0008]: non-exhaustive match: 'Shape.Empty' not covered
```

Add the missing cases, or a `default:` for everything else. `@allow(non_exhaustive)` does not silence this error; `default` is the way out. When the match is meant to ignore the other variants, say so with `default:` and an empty body.

An or-pattern covers what each of its alternatives covers, so `case Shape.Circle(_) | Shape.Rect(_, _):` handles both variants. A case with an `if`, or with a literal, range or other pattern for a field, covers only some values, so its variant still needs another case (`true` and `false` for the same field cover it together). The enum has to be declared in the same file, above the `match`; one that comes from another module, or that a local of the same name hides, is not checked at compile time. A `match` whose cases are only booleans is checked too, but a missing `true` or `false` is only a warning, `W0009`, which `@allow(non_exhaustive)` turns off. Numbers and strings have no end, so a `match` on them is never reported.

A struct pattern that names a field its struct doesn't declare (`case Point { z }:`) is an error, `E0003`, when the struct is declared in the same file above the `match`. Number and struct patterns never make a `match` exhaustive on their own, so they need a `default` only if the value could be an enum variant that goes unhandled.

What the checker cannot see is caught when the program runs: a `match` with a variant pattern and no `default` raises `no case matched value X` (with the line of the `match`) for a value that fits none of its cases. This covers enums from other modules too. A `match` of only literals and names skips instead, as before.

A case that can never run is reported as `W0004`: an earlier case without `if` already fits everything it would (`case 1 | 2:` before `case 2:`, `case 1..9:` before `case 3..4:`, `case Point { x }:` before `case Point { x = 0 }:`; an or-pattern that has a name or `_` among its alternatives fits everything), its enum has no such variant (`Shape.Sqare(s)`), or it is a `default` that a later one replaces. A `default` after every variant is not reported, because the value may be something other than that enum. `@allow(unreachable)` before the `match` turns that check off for it.

## `if` and `match` as expressions

`if` and `match` also work where a value is wanted:

```lua
local label = if score >= 90 then "A" elseif score >= 80 then "B" else "C"

local area = match shape {
    case Shape.Circle(r): math.pi * r ^ 2
    case Shape.Rect(w, h): w * h
    default: 0
}
```

An `if` expression has one expression in each branch and no `end`. The `else` is required, because the expression has to produce a value. Only the branch that is taken runs. Unlike `cond and a or b`, a branch may be `false` or `nil`: `if ok then false else true` gives `false`. The expression reaches as far to the right as it can, so `if a then 1 else 2 + 3` is `2 + 3` in the else branch; use parentheses to stop it. A call in a branch gives its first value only. At the start of a statement `if` is still the statement.

A `match` expression takes the same patterns and guards as the statement, and each case has one expression, which ends at the next line or at a `,`. Both `match x { ... }` and `match x ... end` work. A value that fits no case and has no `default` is a runtime error (`no case of the match expression on line N matched`) instead of `nil`. `neyuki lint` reports the same unreachable and non-exhaustive cases as for the statement. A name `match` that is followed by something other than a subject (`match = 1`, `match(x)`) is still an ordinary name.

The type of either is the union of the types of its branches. Their branches are expressions, so `return`, `break` and `continue` cannot be used inside them, and a literal condition (`if true then a else b`) is folded to its branch. They are compiled to plain branches wherever they are written, with no function call, so they cost the same as the `if` statement that assigns a variable.

## Functions

```lua
local function greet(name: string, greeting: string?): string
    return `{greeting ?? "Hello"}, {name}!`
end

local square = function(x) return x * x end

local function divide(a, b)
    if b == 0 then return nil, "division by zero" end
    return a / b
end
local result, err = divide(1, 0)
```

Functions are values: pass them around, store them in tables and return them. They capture the local variables around them (closures).

```lua
local function counter()
    local n = 0
    return function() n += 1; return n end
end
local next = counter()
print(next(), next()) --> 1	2
```

A final `...` parameter collects any extra arguments. `{...}` packs them into a table, `select("#", ...)` counts them, and `f(...)` passes them on.

```lua
local function sum(...: number): number
    local total = 0
    for _, n in { ... } do total += n end
    return total
end
```

A call or `...` at the end of an argument list, a `return` list, a table constructor or the right side of an assignment keeps all of its values. Anywhere else it gives only the first one. Wrapping it in parentheses also keeps just the first value:

```lua
local function three() return 1, 2, 3 end
local a, b, c, d = 0, three()   -- 0  1  2  3
local x, y = three(), "end"     -- 1  "end"
print(select("#", (three())))   --> 1
local function first(...) return (...) end
```

## Methods and objects

`object:method(args)` calls `object.method(object, args)`, and `function T:method()` defines a function whose first parameter is `self`. A `struct` declares a type with a fixed set of fields, and methods are added to it the same way:

```lua
struct Vector {
    x: number,
    y: number = 0,          -- a default
    label: string?,         -- optional, nil unless given
}

function Vector:length(): number
    return math.sqrt(self.x ^ 2 + self.y ^ 2)
end

function Vector:__add(o: Vector)
    return Vector { x = self.x + o.x, y = self.y + o.y }
end

function Vector:__tostring()
    return `({self.x}, {self.y})`
end

local v = Vector { x = 3 }              -- by name
local w = Vector.new(3, 4)              -- by position, in declaration order
print(tostring(v + w), (v + w):length()) --> (6, 4)	7.211102550927978
```

`struct Name { ... }` declares a local called `Name`, like `enum` does. Fields are separated by `,` or `;` (or a line break), and a trailing separator is allowed. Each is `name`, `name: type` or either one followed by `= default`.

**Construction.** `Name { field = value, ... }` is a call of `Name` with one table (`f { ... }` is `f({ ... })` for any function, except right after a condition or loop header, where `{` opens the block), and `Name.new(a, b, ...)` takes the values in the order the fields were declared.

- A field that has a default takes it when the value is missing or `nil`. The default is an expression, evaluated again for every instance, so `tags: {string} = {}` gives each instance its own table.
- A field whose type is `T?` (or a union with `nil`) is optional: it is `nil` unless given.
- Every other field is required. Leaving it out raises an error that names it, `missing field 'x' of struct Vector`.
- A name that is not a field raises `unknown field 'z' for struct Vector`. The checker reports it when the table is written in the call (`Vector { x = 1, z = 2 }`) and the program is not run; a table built elsewhere (`Vector(t)`) is checked when the program runs. Values are not converted: the types of the fields are checked by the compiler (`Vector { x = "a" }` is rejected), not when the program runs.

**Instances are sealed.** Declared fields can be read and reassigned (`v.x = 5`, `v.label = nil`), but writing a name that was not declared raises `struct Vector has no field 'z'`. Reading one gives `nil`, as for any table, unless a method of that name exists. Methods and metamethods are looked up on the struct, so `function Vector:__add()`, `__eq`, `__lt`, `__call`, `__len` and the rest work as they do with a metatable. A struct has no field called `new`, `is` or one that starts with `__`, because those names belong to the struct itself.

**Type checks.** `getmetatable(v) == Vector`, and `Vector.is(v)` is `true` for an instance of `Vector` (and `false` for anything else, a plain table with the same fields included). `tostring(v)` is `Vector { x = 3, y = 0 }`, with the fields in declaration order and unset optional fields left out, unless you define `__tostring`.

**In annotations.** The name of a struct is a type: `local p: Vector`, `function f(v: Vector): Vector`. A value whose type is a struct has exactly the declared fields, plus the methods written for the struct in the same block, so the checker rejects `v.z` and `v.z = 1` when `v` is known to be a `Vector` (declared with `: Vector`, a parameter, `self` in a method, or the result of `Vector { ... }` or `Vector.new(...)`), and a value of the wrong type for a field. Values with no known type are not checked. Two structs are different types even when their fields match.

```lua
local function norm(v: Vector): number
    return v.z        -- error: struct 'Vector' has no field 'z'
end
```

A struct is scoped like any local: one declared in a block hides an outer struct of the same name, and its type does too. `export struct Name { ... }` is allowed at the top level of a file and marks the struct as a type of the module for tooling, like `export type`; the module still has to return the struct (`return { Vector = Vector }`) for others to use it. `struct` is a keyword only at the start of `struct <Name> {`; `local struct = 1` and `struct(x)` mean what they always did.

A struct is a table underneath, so it works the same on the VM and in native builds. The declaration is lowered to a table that is also the metatable of its instances, with `__index` set to itself, a `__newindex` that refuses undeclared fields, `__tostring`, `new`, `is` and a `__call` that reads the table passed to it. `Name { ... }` and `Name(t)` don't run that function in the usual case: the runtime checks the fields itself, wherever the struct was declared, and the table of a literal becomes the instance instead of being copied. `Name(t)` still copies `t` when something else can see it. The result is the same as running `__call`, and a `__call` you replace is always the one that runs. A declared layout is also what a future native backend can use to keep fields in slots instead of hashed keys; nothing relies on it yet.

### Metatables

Under a `struct` is the mechanism that makes it work, and it is available directly. With metatables a plain table gives classes:

```lua
local Vector = {}
Vector.__index = Vector

function Vector.new(x: number, y: number)
    return setmetatable({ x = x, y = y }, Vector)
end

function Vector:length(): number
    return math.sqrt(self.x ^ 2 + self.y ^ 2)
end

Vector.__add = function(a, b) return Vector.new(a.x + b.x, a.y + b.y) end
Vector.__tostring = function(v) return `({v.x}, {v.y})` end

local v = Vector.new(3, 4) + Vector.new(0, 1)
print(tostring(v), v:length()) --> (3, 5)	5.830951894845301
```

Metatables also provide `__index` and `__newindex` for missing keys, the arithmetic and comparison operators, `__call`, `__len`, `__concat`, `__pairs`, `__tojson`, `__mode` for weak tables and `__gc` for finalizers. `table.freeze(t)` makes a table read-only; a `const function` field cannot be replaced.

## Errors

`error(message)` raises an error; `try(f, ...)` (or `pcall`) runs a function and catches one. An uncaught error stops the script and prints the message with a stack trace.

```lua
local ok, value = try(json.decode, input)
if not ok then
    print("bad input: " .. value)
end
```

`assert(condition, message)` raises `message` when the condition is false or nil.

### Results and `?`

A function can also return its error as a value. `Result` is an enum that is always there, as if every file began with `enum Result { Ok(value), Err(error) }`, and a `?` after a value unwraps one: `Result.Ok(v)?` is `v`, and a `Result.Err` is returned, as it is, from the function the `?` is written in.

```lua
local function parse_port(text): Result
    local port = tonumber(text)
    if port == nil then return Result.Err("not a number: " .. text) end
    return Result.Ok(port)
end

local function address(host, text): Result
    local port = parse_port(text)?          -- returns the Err, if it is one
    return Result.Ok(host .. ":" .. port)
end

match address("localhost", "80") {
    case Result.Ok(a): print(a)             --> localhost:80
    case Result.Err(e): print("failed: " .. e)
}
```

- `?` binds like a call, tighter than every operator: `-f()?` is `-(f()?)`, and `f()? ?? x` falls back to `x` when the `Ok` holds `nil`.
- It ends the chain it is in. `f()?.name` is an [optional chain](#optional-chaining) on the `Result` itself, so write `(f()?).name` to read a field of the value. `f()?[k]`, `f()?(x)` and `f()? ?` are syntax errors.
- The value is evaluated once, and only the first value of a call counts. Anything but a `Result` raises the error `'?' expects a Result, got ...`. It does not catch errors raised with `error`.
- Inside an `if` or `match` expression, an optional chain or a `` `{...}` `` it returns from the function around them. In a function of your own, also one called on the spot, it returns from that function.
- Outside every function there is nothing to return from, so `?` is a syntax error there, and in the default value of a struct field.
- Returning through `?` runs the [deferred calls](#deferred-calls), like `return`, and like `return` it cannot leave a `defer do ... end` block. The arguments of `defer f(x?)` are fine, but not those of `defer a?.f(x?)`.
- A function that uses `?` and declares what it returns has to allow a `Result`: `: number` is an error (`E0003`), `: Result`, `: number | Result` and `: any` are fine.
- A `Result` or type of your own hides the built-in one. `?` works with any enum called `Result` that has the variants `Ok` and `Err`.
- In programs built with `emit-llvm`, `?` needs `--runtime=extern`. `neyuki build --native` always uses that runtime.

## Deferred calls

`defer` puts a call off until the block around it exits, however it exits: at its end, by `return`, `break` or `continue`, or by an error. It keeps the cleanup next to what it cleans up:

```lua
local function firstLine(path: string): string?
    local file = io.open(path, "r")
    defer file:close()
    return file:read()
end
```

- Several deferred calls run in reverse order, the last one first. One that was never reached does not run.
- The block is the innermost one around the `defer`: a function body, a branch of an `if`, a loop's body (so once per iteration) or a `do` block. The file itself is one too. The condition of `repeat ... until` runs before the calls of its body.
- The function and its arguments are evaluated at the `defer`; only the call waits. `defer print(n)` prints what `n` was then. Deferring something that cannot be called is an error at the `defer`.
- `defer do ... end` (or `defer { ... }`) defers a block, which sees the variables as they are when it runs. It cannot be left with `return`, or with a `break` or `continue` for a loop outside it.
- `return f()` calls `f` first. The values to return are fixed before the deferred calls run, and what a deferred call returns is dropped.
- `defer a?.close()` does nothing when `a` is nil.

```lua
do
    local n = 1
    defer print("argument", n)
    defer do print("block", n) end
    n = 2
end
-- block     2
-- argument  1
```

After an error the calls run before `pcall` or `try` returns, before the handler of `xpcall` is called, and before an uncaught error is printed. An error in a deferred call takes the place of the first one, and the remaining calls still run.

A deferred call may yield in a coroutine, also while an error is on its way. `coroutine.close` and `task.cancel` run the pending calls of the coroutine they end, which cannot yield there. A coroutine that is never finished or closed does not run them, and neither does a script that ends with `os.exit` or is stopped by a [limit](#limits).

## Modules

A module is a file that returns a value, usually a table. `require` runs it once and caches the result.

```lua
-- geometry.nyk
local geometry = {}
function geometry.area(w, h) return w * h end
return geometry

-- main.nyk
local geometry = require("geometry")
print(geometry.area(2, 3))
```

The standard libraries (`math`, `string`, `table`, `bit`, `buffer`, `coroutine`, `task`, `utf8`, `debug`, `json`, `os`) are always available as globals. The bundled modules are loaded with `require("@neyuki/name")`: `fs`, `io`, `http`, `net`, `crypto`, `toml`, `csv`, `profile` and `test`.

A `--!importall` [header directive](#header-directives) makes every bundled module available under its own name, without a `require` for each:

```lua
--!importall
fs.write("hello.txt", crypto.randomBytes(8))
```

Only the modules the file names are loaded, and a name the file declares itself keeps its own meaning. The directive applies to the file it is in, not to the modules that file requires.

## Limits

Statements and expressions may nest at most 120 levels deep, and each binary operator in a chain such as `a + b + c` counts as a level. A coroutine can only yield from its own frames, not from inside a function a native library called back (a `table.sort` comparator, a metamethod). The body of a `try` or `pcall` can yield.
