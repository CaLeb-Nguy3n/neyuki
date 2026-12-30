# Globals

Functions available everywhere without `require`. The standard libraries (`math`, `string`, `table`, `bit`, `buffer`, `coroutine`, `utf8`, `debug`, `json`, `os`) are globals too; the `@neyuki/...` modules are loaded with `require`.

## print(...: any): ()

Writes its arguments to standard output, converted with `tostring` and separated by tabs, followed by a newline.

```lua
print("total:", 42) --> total:	42
```

## assert(value: any, message: string?): ...any

Raises `message` (or "assertion failed!") when `value` is `false` or `nil`; otherwise returns all of its arguments.

```lua
local count = assert(tonumber(input), "expected a number")
```

## error(message: any): never

Raises an error with `message`. `try` and `pcall` catch it; uncaught, it ends the script with a traceback.

## try(f: function, ...: any): (boolean, ...any)

Calls `f` with the remaining arguments. Returns `true` followed by the results of `f`, or `false` and the error message if it raised one.

```lua
local ok, value = try(int, "12x")
if not ok then print("not a number: " .. value) end
```

## pcall(f: function, ...: any): (boolean, ...any)

The same as `try`, under Lua's name.

## xpcall(f: function, handler: (any) -> any, ...: any): (boolean, ...any)

Like `pcall`, but an error is passed through `handler` and its result is returned after `false`. Use `debug.traceback` as the handler to keep the stack.

## Result: table

The built-in enum `Result { Ok(value), Err(error) }`, for functions that return an error instead of raising it. A postfix `?` unwraps one: `f()?` is the value of an `Ok`, and an `Err` is returned from the function the `?` is in. See [Results and `?`](../language.md#results-and-).

```lua
local function read_port(text): Result
    local port = tonumber(text)
    if port == nil then return Result.Err("not a number: " .. text) end
    return Result.Ok(port)
end

local function address(host, text): Result
    local port = read_port(text)?
    return Result.Ok(host .. ":" .. port)
end
```

## Result.Ok(value: any?): Result

A success holding `value`, as the field `value` and at index 1.

## Result.Err(error: any?): Result

A failure holding `error`, as the field `error` and at index 1.

## type(value: any): string

The basic type of a value: `"nil"`, `"boolean"`, `"number"`, `"string"`, `"table"`, `"function"`, `"buffer"` or `"thread"`. Integers and floats are both `"number"`.

## typeof(value: any): string

Like `type`, but tells numbers apart: integers report `"bigint"` and floating-point numbers `"float"`.

## tostring(value: any): string

Converts a value to a string, calling its `__tostring` metamethod when it has one.

## tonumber(value: any, base: number?): number?

Converts a string to a number, or returns `nil` if it is not one. With `base` (2 to 36), the string is read as an integer in that base.

```lua
print(tonumber("ff", 16)) --> 255
print(tonumber("abc"))    --> nil
```

## int(value: number | string): number

Converts to an exact integer: floats are truncated toward zero and strings must hold a decimal integer of any size. Raises an error otherwise.

## float(value: number | string): number

Converts a number or numeric string to a floating-point number. Raises an error otherwise.

## require(name: string): any

Loads a module once and returns its value. Standard libraries load by name (`"math"`), bundled modules by `"@neyuki/name"`, registry packages by `"@pkg/user/package"` (installed in the project) or `"@user/package"` (installed with `neyuki pkg install -g`), and any other name is looked up from the entry script's directory, then the working directory, as `name.nyk`, `name/init.nyk`, then under `modules/`, `packages/` and `neyuki_packages/` (where `neyuki pkg` keeps packages, entered through `init.nyk` or `main.nyk`). Paths may not leave the project (`..` and absolute paths are rejected). Every name for the same file shares one loaded value.

## pairs(t: table): (function, table, nil)

Returns an iterator over every key and value of `t`. The key always comes first, so `for k in pairs(t) do` walks the keys. Plain `for k, v in t do` iterates the same way, but with a single variable `for v in t do` walks the values.

## ipairs(t: table): (function, table, number)

Returns an iterator over `t[1]`, `t[2]`, ... stopping at the first `nil`.

## next(t: table, key: any?): (any, any)

The key and value after `key` in `t`'s iteration order, or `nil` at the end. `next(t)` returns the first entry, so `next(t) == nil` tests for an empty table.

Assigning `nil` to the current key while iterating with `next` is allowed: `next(t, k)` still returns the entry after `k`. Adding new keys during the iteration is not.

## select(index: number | string, ...: any): ...any

`select("#", ...)` returns the number of extra arguments; `select(n, ...)` returns the arguments from the `n`th on (negative `n` counts from the end).

## setmetatable(t: table, mt: table?): table

Sets or clears the metatable of `t` and returns `t`. Metatables customize indexing (`__index`, `__newindex`), operators (`__add`, `__sub`, `__mul`, `__div`, `__pow`, `__unm`, `__concat`, `__eq`, `__lt`, `__le`), calls (`__call`), `tostring` (`__tostring`), length (`__len`), iteration (`__pairs`), JSON encoding (`__tojson`), weak references (`__mode`) and finalization (`__gc`).

## getmetatable(t: any): table?

Returns the metatable of `t`, or its `__metatable` field if it has one.

## rawget(t: table, key: any): any

Reads `t[key]` without invoking `__index`.

## rawset(t: table, key: any, value: any): table

Writes `t[key] = value` without invoking `__newindex`.

## rawequal(a: any, b: any): boolean

Compares two values without invoking `__eq`.

## rawlen(value: table | string): number

The length of a table or string without invoking `__len`.

## collectgarbage(option: string?, arg: number?): any

Controls the garbage collector, which is incremental on the VM: it marks and sweeps in small slices paid for by allocation, so no pause grows with the size of the heap.

- `"collect"` (the default) abandons a cycle under way and runs a full one.
- `"step", n` does one slice of work worth about `n` KiB of allocation (a basic step for 0 or none), starting a cycle if none is running. It returns `true` when the step finished a cycle.
- `"incremental", pause, stepmul, stepsize` sets the parameters that are given (0 or `nil` keeps one) and returns `"incremental"`. `pause` is the percentage of the heap a cycle leaves that the heap grows to before the next one starts (default 200), `stepmul` how much work each allocated byte pays for, in percent (default 200), and `stepsize` the base-2 logarithm of the bytes allocated between two steps (default 13, 8 KiB). A smaller step shortens the worst pause and costs more steps.
- `"setpause", n` and `"setstepmul", n` set one parameter and return the previous value.
- `"generational"` is not supported.
- `"count"` returns the memory in use in KiB, `"stop"` and `"restart"` pause and resume automatic collection and `"isrunning"` reports whether it is running.

Native builds still collect stop-the-world; see [Garbage collection in native builds](../runtime.md#garbage-collection-in-native-builds).

## warn(...: any): ()

Writes `warning: ` and its arguments to standard error.

## _G: table

The table of global variables.

## _VERSION: string

The running version, such as `"Neyuki 0.2.0"`.
