# Tools and runtime

## The `neyuki` command

```text
neyuki script.nyk [args...]       run a script (short for `neyuki run`)
neyuki run <file> [args...]       run a .nyk script or .nykb bytecode file
neyuki lint [--json] [--stdin] <file>
neyuki compile <file> [out]       compile to bytecode (default: <file>b)
neyuki repl                       interactive session
neyuki test [filter|path...]      run .nyk test scripts (default: tests/)
neyuki build [project]            build a standalone app executable
neyuki unpack <app> [-o dir]      extract a built app's scripts and assets
neyuki pkg <command>              manage the project manifest and packages
neyuki dap                        Debug Adapter Protocol server on stdio
neyuki lsp                        Language Server Protocol server on stdio
neyuki disasm <file>              print the bytecode the compiler emits
neyuki decompile <file> [out]     turn .nykb bytecode back into source
neyuki dump-ir <file>             print the IR before and after optimization
neyuki emit-llvm <file> [out.ll]  emit LLVM IR (experimental)
neyuki build --native [path]      compile a script or project to a native executable (experimental)
neyuki help | --version [--verbose]  --verbose also prints the interpreter (threaded or loop)
```

Arguments after the script path reach the script through `os.args()`. A script that fails prints the error with a stack trace and exits with status 1; `os.exit(code)` chooses the status explicitly. When the main chunk returns while tasks from the [`task` library](reference/task.md) are still waiting, the script keeps running until none is left; if any task raised an error, it then exits with status 1. The REPL keeps running tasks while it waits for input, and leaves the ones still waiting when its input ends. A task that runs `ui.run` or polls with `ui.poll(timeout)` counts as waiting until its windows are closed, so the script stays alive for it, and the window is served whenever the main program calls `task.wait` or has finished (a main program that computes without waiting freezes the window; see [`task`](reference/task.md#windows-in-a-task)).

`neyuki test` runs every `.nyk` file directly in `tests/` (subdirectories are not scanned). Arguments select a subset: an argument containing a path separator (such as `tests/json.nyk` or `./suite`) or naming a directory or `.nyk` file runs that target, while a bare name is matched as a case-sensitive substring against file names in `tests/`.

### Checking without running

`neyuki lint` reports what the checker finds, the same checks `run` performs before executing: syntax errors, undefined names, assignments to `const` variables, values that do not match their type annotations, unused variables and parameters, shadowed names, unreachable code, and `match` statements with [cases that never run or variants that have none](language.md#coverage). Errors stop a script from running; warnings do not.

```text
warning[W0001]: unused variable 'total'
 --> report.nyk:4:7
  |
4 | local total = 0
  |       ^^^^^ variable declared here but never used
  |
  = help: if this is intentional, prefix with an underscore: '_total'
```

`--json` prints the diagnostics as a JSON array of `{ severity, code, message, line, column, endLine, endColumn, help? }` (1-based, end exclusive) for editors and CI, and `--stdin` reads the source from standard input, so an editor can check a buffer that has not been saved.

### Bytecode

`neyuki compile app.nyk` writes `app.nykb`, which `neyuki run` loads without parsing or checking. Bytecode is verified before it runs, so a damaged or hand-made file is rejected instead of crashing the VM.

The bytecode format changes between Neyuki versions. A `.nykb` written by another version is rejected with an error naming both formats; recompile it with `neyuki compile`. When `require` meets such a file and the `.nyk` source sits next to it, it compiles the source instead.

`neyuki decompile app.nykb` prints the bytecode as Neyuki source (or writes it to `[out]`). Bytecode keeps the names of locals, parameters and upvalues, but not comments, formatting, type annotations or the names of temporaries, so the result is equivalent source rather than the original text: temporaries are named `t1`, `t2`, ..., and loops come back as `while`, `for` or `while true` with `break` and `continue`. A function that uses `defer`, or whose control flow does not fit those shapes, such as hand-written bytecode, keeps its signature and its disassembly in a comment, and calls `error` if it runs. Given a `.nyk` file, `decompile` compiles it first, which shows what the decompiler makes of the compiler's output.

### LLVM IR

`neyuki emit-llvm [-O0|-O1] app.nyk [app.ll]` compiles a script to textual LLVM IR, which `lli app.ll` runs and `clang app.ll -o app` turns into an executable. The backend is experimental; see below for what the native runtime supports.

The module starts with the `target triple` and `target datalayout` that the installed clang uses for the host (`$NEYUKI_CLANG`, else `clang` on `PATH`), so clang compiles it without overriding the triple; `--target <triple>` picks another one. Without clang the module names the host triple only and LLVM supplies the data layout.

`--runtime=builtin` (the default) defines the runtime functions in the module as stubs, which is what lets `lli` run it on its own. `--runtime=extern` only declares them, for linking with `libnyk_rt.a` from [`crates/nyk_rt`](../crates/nyk_rt), which implements globals, closures, tables, table iteration (`next`, `pairs`, `ipairs` and `for k, v in t`), `..` and `#`, multiple values, core builtins (`type`, `typeof`, `tostring`, `tonumber`, `int`, `float`, `assert`, `error`, `pcall`, `xpcall`, `try`, `warn`, `select`, `setmetatable`, `getmetatable`, `rawequal`, `rawget`, `rawset`, `rawlen`), the `math`, `string`, `table`, `buffer`, `os`, `coroutine`, `task`, `bit` (also as `bit32`), `utf8` and `json` libraries (coroutines are stackful, each on its own 8 MiB stack, and yield anywhere the VM's can: not across a native callback such as `table.sort`'s comparator; tasks keep the program running after the main chunk returns and fail it when one raised an error, as on the VM), the natives of `@neyuki/io`, `@neyuki/fs`, `@neyuki/net`, `@neyuki/crypto`, `@neyuki/http`, `@neyuki/toml`, `@neyuki/csv`, `@neyuki/yaml` and `@neyuki/ffi`, embedded assets and `require` so far. **Tables exist only there:** with `--runtime=builtin` they are stubs (a read gives `nil`, a write does nothing, `#t` is 0, though each table is still a distinct value), because a hash table is not worth writing in IR, so a program that uses tables needs `neyuki build --native`. The parity tests run the table cases against the native build only. Values cross into that library as a tag byte and 64 raw bits, results come back through a pointer, so the boundary has the same calling convention on Linux, macOS and Windows (the comments at the top of `crates/nyk_rt/src/lib.rs` have the details).

`neyuki build --native [-O0|-O1] [--target <triple>] [--asset <path>]... [--summary all|failures|none] [app.nyk | project] [-o app]` does all of it: it emits the IR for the external runtime, compiles it with clang and links it with `libnyk_rt.a` through the system linker. It looks for the library given with `--rt-lib`, else in `$NEYUKI_RT_LIB`, else next to the `neyuki` executable, where releases and the install scripts put it, else where [`neyuki target add`](#building-for-another-platform) downloads it to; in a clone, `cargo build --release --manifest-path crates/nyk_rt/Cargo.toml` builds it, and it has to be rebuilt when the runtime changes: linking fails with an undefined `__nyk_abi_<n>` when the library has another version of the ABI than the compiler. The system libraries the Rust standard library inside it needs (on Linux `-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc`, as `cargo rustc -- --print native-static-libs` reports them, plus `-lssl -lcrypto` on ELF targets only when `@neyuki/net` or `@neyuki/http` is used) are added for the target, or taken from `$NEYUKI_RT_NATIVE_LIBS`.

While it builds, a terminal shows the step it is on (`[3/6] emit LLVM IR...`), and at the end it prints a summary to standard error in the style of `zig build --summary all`: the build as a tree of steps, each with its status, what it did and how long it took, down to the modules it compiled and the assets it embedded:

```text
Build Summary: 7/7 steps succeeded
install game success
└─ link game success 5.7 MiB 186ms
   ├─ compile game.o success clang -O2, 85 KiB 340ms
   │  └─ emit LLVM IR success x86_64-pc-linux-gnu, 41 functions, 445 KiB 6ms
   │     ├─ resolve modules success 3 modules 17ms
   │     │  ├─ main.nyk 1 function
   │     │  ├─ @neyuki/fs bundled, 37 functions
   │     │  └─ lib/wav.nyk 3 functions
   │     └─ embed assets success 2 files, 2 KiB 139us
   │        ├─ assets/level.txt 14 B
   │        └─ assets/sfx/boom.wav 2 KiB
   └─ runtime success libnyk_rt.a 3us
```

A step that fails is marked `failure`, the steps that need it `transitive failure`, and the ones that never ran `skipped`. `--summary failures` prints the summary only when the build fails, and `--summary none` never. Colors follow the terminal and `NO_COLOR`.

#### Building for another platform

`--target <triple>` needs `libnyk_rt` for that target, which `neyuki target add <triple>...` downloads from the GitHub release of the running version, checks against its `SHA256SUMS` and puts in `~/.neyuki/targets/v<version>/<triple>/` (`$NEYUKI_HOME/targets/...` if set). `neyuki target list` prints the installed targets and those the release has. Run `target add` again after upgrading Neyuki, since the library only works with the version it was released with; directories of older versions can be deleted. A Neyuki from `cargo install` comes without the host's library, and `target add` downloads that one too. One built from a clone should not use downloaded libraries, since the runtime may have changed after the release; build `crates/nyk_rt` there instead, with `--target <triple>` for another platform, and pass the library with `--rt-lib`. `$NEYUKI_DOWNLOAD_URL` replaces `https://github.com/neyuki-lang/neyuki/releases/download` for a mirror.

Linking also needs the system libraries of the target. For Windows, install MinGW-w64 (`mingw-w64-gcc` on Arch, `gcc-mingw-w64-x86-64` on Debian and Ubuntu, `mingw-w64` in Homebrew), which clang finds on its own:

```bash
neyuki target add x86_64-pc-windows-gnu
neyuki build --native --target x86_64-pc-windows-gnu app.nyk -o app.exe
```

The executable needs no MinGW DLLs. On Windows itself, the release's `x86_64-pc-windows-msvc` library is used, with the Visual Studio Build Tools. There is no `libnyk_rt` for ARM64 Windows.

#### Standard library and assets

The `math`, `string` (with `s:upper()` style methods on strings), `table`, `buffer`, `bit` (also the global `bit32`), `utf8` and `json` libraries are part of `libnyk_rt`, as globals and as what `require("math")` or `require("@neyuki/math")` returns. They are ports of the VM's, with the same Lua patterns, `string.format` conversions and error messages. A seeded `math.random` gives the same sequence as on the VM. Library functions call back into the program, so `table.sort` takes a comparator, `string.gsub` a replacement function, and `string.gmatch` works in a `for` loop and when called directly.

The [`os`](reference/os.md) library is there too, as the global `os` and `require("@neyuki/os")`: `clock`, `time`, `date` (with the same strftime codes and local time zone as the VM), `difftime`, `getenv`, `sleep`, `exit`, `args` (the arguments after the executable), `run`, `app` (always `{ bundled = false }`), `dataDir`, `configDir`, `cacheDir`, `spawn` and `singleInstance`. `os.run` and `os.sleep` block the whole program, tasks included. `os.spawn` returns the same connection objects as `@neyuki/net`, and `os.singleInstance` works with `wait` offloaded to the background worker pool; `os.protect` and `os.unprotect` are not available yet and fail when called.

`require("@neyuki/io")`, `require("@neyuki/fs")`, `require("@neyuki/net")`, `require("@neyuki/crypto")`, `require("@neyuki/http")`, `require("@neyuki/toml")`, `require("@neyuki/csv")`, `require("@neyuki/yaml")` and `require("@neyuki/ffi")` compile in the bundled `lib/*.nyk` modules like any other module, on top of their natives in `libnyk_rt` (`__io_write`, `__fs_read`, `__net_connect`, `__crypto_hash`, `__http_request`, `__toml_decode`, `__csv_decode`, `__yaml_decode`, `__ffi_open`, ...). Blocking `@neyuki/net`, `@neyuki/http`, `os.spawn` and `os.singleInstance` operations run on a background worker pool so inside a task only that task suspends. `io.write` and `print` share C's stdout, so their output stays in order. Other standard library modules (`log`, `test`, ...) are a build warning and fail when the program runs. Native builds have no permission sandbox (`--allow-read` and friends).

The project's assets are embedded in the executable, chosen as `neyuki build` chooses them: the `assets` of `[app]` in `neyuki.toml`, else the `assets` directory if there is one, plus every `--asset`. As in a bundled app, an embedded file shadows the disk under its path in the project: `fs.read("assets/level.txt")` and `fs.readBuffer("assets/sfx/boom.wav")` (a [buffer](reference/buffer.md) for binary data such as audio) read the copy inside the executable wherever it runs from, `fs.list`, `fs.isDir`, `fs.exists` and `fs.info` see the embedded directories, and writing to an embedded path is an error (`` `assets/level.txt` is bundled with the app and read-only``). Paths are normalized first, so `./assets//level.txt` is the same file. Every other path is the real file system. Each asset is a constant in the LLVM module that `main` registers with `__nyk_asset` before the entry script runs.

Within what it supports, a program prints what it prints on the VM, with these differences:

- With `libnyk_rt`, integers have any size, as on the VM: arithmetic is done inline on 64-bit integers, and the runtime takes over when a result does not fit. `--runtime=builtin` has 64-bit integers only, which wrap on overflow: `9223372036854775807 + 1` gives `-9223372036854775808` and `1 << 64` gives `0`.
- `//` and `%` round toward negative infinity, so `-5 // 3` is `-2` and `-5 % 3` is `1` (the result of `%` has the sign of the divisor), for integers and floats alike. A zero divisor is an error for both; `/` follows IEEE 754 and gives an infinity or NaN.
- An error that nothing catches prints `runtime error: <message>` to standard error, then the file and line and a stack trace, and exits with status 1. The paths are relative to the entry script's directory, and the source line itself is not shown, as the executable does not contain it. LLVM may leave out a call that was the last thing its function did. macOS and MSVC builds and stripped executables print only the message. `pcall`, `xpcall` and `try` catch errors as on the VM, returning `false` and the message (which has no source location either). With `libnyk_rt` the error unwinds through the generated code to the catching call, so a `pcall` costs a little, while an error that nothing catches still exits where it is raised.
- A closure shares the variables it captures with the function that declared them and with other closures, as on the VM, and a loop body gets fresh variables on each iteration.
- Tables follow the VM's array and hash split and deterministic iteration order (`next`, `pairs`, `ipairs` and direct `for` loops, including single-variable value loops and removing the current key during `next`), so `#t`, `t[1.0]` being `t[1]`, assigning `nil`, and the errors for a nil or NaN key (`table index is nil`, `table index is NaN`) or for indexing a non-table (`attempted to index a nil value`, `attempted to set a field on a nil value`) are the same. They can be frozen (`table.freeze`, which the standard libraries' own tables are) and have metatables, which work as on the VM: `__index` and `__newindex` (tables or functions), `__add`, `__sub`, `__mul`, `__div`, `__pow`, `__unm`, `__concat`, `__eq`, `__lt`, `__le`, `__call`, `__len`, `__tostring` (for `tostring`, `print` and `string.format`'s `%s`), `__pairs`, `__metatable`, `__mode` and `__gc`. The arithmetic and comparison operators stay inline and only test for a table on their slow path. Indexing a string looks the key up in the string library, so `s:upper()` works.
- Memory is reclaimed by a [garbage collector](#garbage-collection-in-native-builds) in `libnyk_rt` that runs now and then, where the VM frees most values the moment they become unreachable. So a `__gc` finalizer runs later than on the VM unless the program calls `collectgarbage()`.
- Floats print, concatenate and convert via `tostring` as on the VM, in the shortest form that reads back as the same number (`1/3` is `0.3333333333333333`, `100.0` is `100`). Only `--runtime=builtin` prints them with `printf("%g")` (`0.333333`).
- With `--runtime=builtin`, strings end at their first zero byte, for `==`, `<` and `..` as well.
- A function prints as `function`, without the name the VM shows (`function(add)`).
- Functions take and return any number of values, as on the VM. A missing argument is `nil` and a surplus one is dropped; `...` holds the arguments after the named parameters, in a function that declares it, and `select("#", ...)` and `select(n, ...)` count and slice them. A call that is the last in an argument list, a table constructor, a `return` or an assignment gives all its results, and a call in parentheses or in any other position gives exactly one (`nil` when it returns none). A function that ends without a `return`, or with a bare `return`, gives one `nil`, as on the VM.
- Every generated function takes `(ptr env, ptr args, i32 argc)` and returns the number of results, which it leaves in a return area that `__nyk_ret_buf` owns (the comments at the top of `src/compiler/llvm/runtime.rs` have the details). That is the same for a direct call, a call through `__nyk_call_dyn` and a closure. A call with a spread argument copies the arguments to the stack for the duration of the call, so the number of values is limited by the stack. Both runtimes do this, so multiple values work with `--runtime=builtin` as well, but the builtins (`select`, `pairs`, `tostring`, ...) and everything that uses tables (`{...}`, `#{...}`) need the native build.

#### Garbage collection in native builds

`libnyk_rt` frees strings, tables, closures, captured variables, buffers, big integers and coroutines that the program can no longer reach, cycles included. It is a stop-the-world mark and sweep collector: once the program has allocated as much as survived the last collection (and at least 4 MiB), the next allocation or library call pauses it for a full collection. The pause grows with the amount of live data.

`collectgarbage` takes the same options as [on the VM](reference/globals.md#collectgarbageoption-string-arg-number-any), and `__gc` and `__mode` work as there, with these differences:

- `"step"` does a whole collection, so it always returns `false`, and `"count"` includes garbage that has not been collected yet.
- An entry of a weak table is removed before the finalizer of the table it refers to runs, not after.
- The collector finds the values in use by scanning the machine stack and registers, where the generated code leaves them, and takes every word that looks like the address of a value for one. A leftover word can keep a value, and what it refers to, alive for longer than the program needs it. Programs should not count on one particular value being gone after `collectgarbage()`.
- A coroutine that is suspended and unreachable is closed by the next collection. Its [deferred calls](language.md#deferred-calls) do not run, as on the VM.

The `--runtime=builtin` runtime never frees anything. On processors other than x86-64 and AArch64, native builds do not collect either.

To look for a bug in the collector or the runtime, run the executable with `NEYUKI_GC_STRESS=1`: it then collects at every point where it could and overwrites what it frees, so a value freed too early fails at once. This is very slow.

#### Projects and `require`

`emit-llvm` and `build --native` take a script or a project, a directory whose `neyuki.toml` names the `entry` (`main.nyk` when there is none), like `neyuki build [project]`; `build --native` with no path builds the working directory. A project is found at build time, because the executable has no compiler and no source files: every `require("name")` whose argument is a constant string (`require("util/x")`, `require("@pkg/janis/frost")`) is resolved by the rules of [`docs/modules.md`](modules.md) (the entry script's directory, `init.nyk` for directories, `./x.nyk` and `x.y` spellings, `@pkg/` packages in `neyuki_packages`), and the modules it finds are searched for further requires in turn. All of them are compiled into the one LLVM module, each with its own symbol prefix (`nyk_fn_*` for the entry script, `nyk_m<N>_fn_*` for module `N`), so two modules that both define `helper` do not clash. They share the string constants and the user globals, as they share globals on the VM.

`main` registers every module with the runtime under each name the project requires it by (`__nyk_module(name, closure)`). `require` is a builtin of `libnyk_rt` that looks the name up, runs the module's chunk with no arguments the first time and keeps its first result, so a module runs once whatever its spelling, and returns the kept value afterwards (`nil` for a module that returns nothing). While a module runs, a `require` of it, as in a cycle, returns an empty table, as on the VM. The runtime holds no borrow of its module registry or of a table while the chunk runs, so a module may require others and use tables freely. A runtime error in a module ends the program, as everywhere in the native runtime.

A `require` whose argument the program builds is followed as far as its constant start: `` require(`scenes/{name}`) `` or `require("scenes/" .. name)` compiles in every `.nyk` file of the project whose path starts with `scenes/` (or `scenes.`, the dotted spelling), relative to the entry script's directory or to the working directory, skipping hidden directories and `neyuki_packages`. `main` also registers every file module under those paths (`__nyk_module_path(path, root, closure)`), and `require` resolves a name it was not built with the way the VM does, trying `x.nyk`, `x/init.nyk`, `x/mod.nyk`, `x/index.nyk`, the search patterns of [`docs/modules.md`](modules.md) and `x.y` as `x/y`, under the entry script's directory first. So a loop that loads every file of a directory works natively as long as the name starts with the directory. A file under the prefix that does not compile is a warning, and requiring it fails when the program runs; so does a prefix that matches no file.

A module that does not exist is a **build error** that names the file that requires it (`main.nyk: cannot find module 'nope'`), where the VM fails only when the line runs. A `require` whose argument neither is nor starts with a constant string (`require(name)`) is a build **warning**: at run time it succeeds if the string names a module the project compiled in (by name, or by its path as above), and fails with `cannot find module` otherwise. What native builds cannot include yet is a warning at build time and the same failure at run time: the standard library modules other than those [above](#standard-library-and-assets) and `.nykb` bytecode.

[Native packages](#native-packages) work: the build picks each required package's library for the target it builds for (`--target aarch64-apple-darwin` takes the `aarch64-macos` one) and embeds it in the executable, registered with `__nyk_native_module(name, package, file, data, len)`. The first `require` of it writes the library to `~/.neyuki/native-cache/rt-<hash>/` (`$NEYUKI_HOME` if set), unless an identical copy is already there, loads it and returns a frozen table of its functions and `close`, as on the VM, so the package's directory is not needed at run time. `libnyk_rt` implements the [extension ABI](reference/ffi.md#native-extensions) (version 2, `include/neyuki_ext.h`) itself, with two differences: there is no sandbox, so `check_permission` allows everything; and an error in a script function that an extension calls comes back to the extension as an error result, as on the VM, so it reaches the script's `pcall` when the extension passes it on. `task_park`, `set_waker`, `next_due` and `run_tasks` drive the native `task` scheduler as they drive the VM's (background completions call the waker `set_waker` installs), so `task.spawn(function() ui.run(...) end)` works. Services work, so `@nyk/gpu` finds the windows of `@nyk/ui`. The `--runtime=builtin` runtime has no `require` (it is nil there), so a project is only useful with `--runtime=extern` or `build --native`; `emit-llvm` still emits it.

### Building apps

`neyuki build [project]` writes a standalone executable that holds the entry script, the modules it needs and an asset folder (default `assets`) in an embedded read-only file system, so `fs.read("assets/logo.png")` and `require` resolve inside the bundle. Options: `-o`/`--out`, `--name`, `--version`, `--icon`, `--asset` (repeatable), `--console` (keep the Windows console window), `--runtime` and `--no-runtime`. The `[app]` section of `neyuki.toml` sets `name`, `identifier`, `icon`, `assets`, `publisher` and `copyright`. A built app reads its own details with [`os.app()`](reference/os.md). Bundled files are deflated when that makes them noticeably smaller (scripts, native libraries, uncompressed assets) and stored as they are otherwise (PNGs, fonts and other already compressed files); the app sees their original contents. Symlinks are not bundled: one inside an asset directory is skipped with a warning, and listing one as an asset is an error. A single file may be at most 512 MiB and all files together 1 GiB.

`neyuki build --no-runtime` leaves the runtime and the registry packages out, for people who already have Neyuki installed. It writes the bundle as `dist/<name>.nykpak` (or `-o <path>`, which names the files `<path>.nykpak`, `<path>` and `<path>.cmd`) with two launchers next to it: a shell script for Linux and macOS and a `.cmd` file for Windows. Each runs the bundle with the `neyuki` on `PATH` (`neyuki run <name>.nykpak`, which also works by hand). When there is none, it exits with 127 (9009 on Windows) and prints the command that installs Neyuki: `curl -fsSL https://neyuki.cc/install.sh | sh` from the shell launcher, the PowerShell one from the `.cmd` file (see [Install](https://github.com/neyuki-lang/neyuki#install)). The app then loads its `[dependencies]` from the global packages instead of the bundle. Before it starts, the runtime checks that it is at least the version that built the app and that each dependency is installed globally at a version matching the manifest's requirement; if not, it lists what is missing and prints the `neyuki pkg install -g` command that installs it. `--icon` and `--console` have no effect on such a build, and `--runtime` cannot be combined with it. Neyuki releases before this option cannot run a `.nykpak`, and releases before 0.14 cannot run one with compressed files; newer releases still run older `.nykpak` files.

`neyuki unpack <app>` extracts a built app into a directory (default `<app>-unpacked`, or `-o`/`--out`). It accepts the executable, a macOS `.app` or the `app.nykpak` inside one. Scripts are bundled as they are in the project, so `.nyk` files come back as their source; every `.nykb` file is also written next to itself as decompiled `.nyk` (unless the bundle already has that file, or with `--no-decompile`), and the app's metadata goes to `bundle.toml`. Building an app does not hide its code.

### Debugging

`neyuki dap` speaks the Debug Adapter Protocol on standard input and output, which the VS Code extension uses for breakpoints, stepping, the call stack and variables. Scripts can also inspect themselves with the [debug library](reference/debug.md) and time functions with [@neyuki/profile](reference/profile.md).

### Tests

A test file counts as failed when it raises an error. A file written with [@neyuki/test](reference/test.md) declares its tests with `describe` and `it`; they run once the main chunk returns, print a line each and a summary line, and raise an error when one fails. Snapshots are kept in a `__snapshots__/` folder next to each test file; set `NEYUKI_UPDATE_SNAPSHOTS=1` to replace the ones that changed.

### Editor support

`neyuki lsp` speaks the Language Server Protocol on standard input and output, so any editor with an LSP client gets diagnostics (the same checks as `neyuki lint`), formatting (as `neyuki fmt`), hover, go to definition, the document outline, completion and signature help.

What the server knows about the standard library is the [library reference](reference/README.md), compiled into the `neyuki` executable. Completion after `ns.` (for the standard libraries and every bundled module, also through `local x = require("@neyuki/x")` and the names `--!importall` adds), methods after `x:` when the type of `x` is known from an annotation or from a call such as `log.new(...)`, module names inside `require("`, hover and signature help therefore always match the installed version, and upgrading Neyuki upgrades the editor features with no editor update. The server reports its name and version in the `serverInfo` of the `initialize` result. Snippet insertion is used only for clients that advertise `snippetSupport`.

The modules of the project are read as well. A `require` string is resolved the way the runtime resolves it (the search patterns of [Modules and packages](#modules-and-packages), relative to the file that requires it and then to the project root, the directory of the nearest `neyuki.toml`), the file is parsed, and nothing in it is ever run. The unsaved text of an open document is used instead of the file, and a file that does not parse keeps the last shape that did. What the server works out from a module is what it returns:

- `local m = {}` ... `return m` with `function m.name(...)`, `function m:name(...)`, `m.name = value` and the fields of the constructor, or `return { a = a, b = function() end }`, or `return require("other")`; for each member the parameter and return annotations and the `--` comment lines directly above it, which show up in completion, hover and signature help. One level of nested tables is followed.
- `type` and `export type` declarations.

Then `local k = require("khione")` followed by `k.` lists the members of the module (and `k:` its methods); `export type` names complete in annotations after `k.`, and a bare `Name`, a built-in type or a module that exports types completes there too. `local o: k.Options = { ` lists the fields of the record in the table constructor, and `o.` lists them for a value annotated with a record alias, local or exported, including a function parameter such as `options` in `function khione.new(options: Options)` and the elements of `events: {ui.Event}` in `for _, e in events do`. Hover shows the text of an alias, and go to definition leads from `k.new`, `k.Options` and `k` into the module and from the string of `require("khione")` to its file (the bundled modules have no file). `require("` offers the bundled modules, the dependencies of `neyuki.toml` and the `.nyk` files of the project (a bounded walk that skips `target`, `node_modules`, `neyuki_packages` and hidden directories; `./` narrows the list to files).

Anything that cannot be worked out statically is left out rather than guessed: members added inside functions or conditions, tables built in loops, computed field names, the members of a value returned by a call (apart from a return annotation that names a record), types that are not one name or a record (unions, functions) and the structure of a record that is only written inline. Methods of a type that is not a library type are not listed after `x:`. A document that has never parsed has no types of its own to complete; type completion for a document needs one text that parsed since it was opened.

Diagnostics are the checks of `neyuki lint`, published with the codes and severities of the linter (error, warning, information, hint), the help text under the message, and `W0001`, `W0002` and `W0004` tagged as unnecessary code so that clients fade it out. References, rename and document highlights work on the names of one document with the scopes of the parser (rename is refused for globals, for fields, and for a name with a use the server cannot place), folding ranges cover blocks, multi-line tables and runs of comments, and `workspace/symbol` searches the functions and types of the open documents.

## Modules and packages

`require(name)` loads a module once and returns what it returned:

- the standard libraries by name: `require("json")`, also available as globals;
- bundled modules by `@neyuki/` name: `require("@neyuki/http")`;
- registry packages: `require("@pkg/user/package")` from the project's `neyuki_packages/` (outside a project, from the global packages), and `require("@user/package")` from the global packages that `neyuki pkg install -g` installs. Without a module path the package's `entry` file loads; `require("@pkg/user/package/lib/util")` loads `lib/util.nyk` inside it;
- anything else as a file from the entry script's directory, then the working directory: `name.nyk`, `name/init.nyk`, then the same under `modules/`, `packages/` and `neyuki_packages/` (where `neyuki pkg` keeps packages, entered through `init.nyk` or `main.nyk`). Every name for the same file (`ui/button`, `ui.button`, `ui/button.nyk`) loads it once.

Paths in `require` may not contain `..` or be absolute.

### The package registry

Packages are published to [neyuki.cc/packages](https://neyuki.cc/packages) under their author's username or an organization, as `@user/package` or `@org/package`. A published version never changes; its owners can only yank it, which hides it from new installs while lockfiles that already name it keep working.

```text
neyuki pkg init [name]              create neyuki.toml (entry = "init.nyk")
neyuki pkg add <pkg>[@req] ...      add dependencies and install them
neyuki pkg remove <pkg> ...         remove dependencies
neyuki pkg install [--frozen]       install what neyuki.toml and neyuki.lock list
neyuki pkg update                   move every dependency to its newest matching version
neyuki pkg list                     show installed packages
neyuki pkg install -g <pkg> ...     install for your user, for require("@user/package")
neyuki pkg remove -g <pkg> | list -g
neyuki pkg search <words> | info <pkg>
neyuki pkg login [token] | logout | whoami
neyuki pkg publish [--dry-run]      upload this project as a new version
neyuki pkg yank <version> [--undo]  hide a version from new installs
neyuki pkg owner list [pkg]         show who may publish a package
neyuki pkg owner add [pkg] <user>   let someone publish and yank it
neyuki pkg owner remove [pkg] <user>
neyuki pkg org create <org>         create an organization, owned by you
neyuki pkg org list [org]           your organizations, or one's members and packages
neyuki pkg org add <org> <user> [--owner]
neyuki pkg org remove <org> <user>  remove a member, or leave
neyuki pkg org role <org> <user> <owner|member>
```

Dependencies go in `neyuki.toml` with quoted keys, and requirements use `^`, `~`, `=`, `>`, `>=`, `<`, `<=`, `*` or a comma-separated range such as `">=1.2, <2"`. A bare version means `^`. A prerelease only matches a requirement that names a prerelease of the same version.

```toml
[package]
name = "@yuki/router"
version = "1.0.0"
description = "Small URL router for @neyuki/http"
entry = "init.nyk"
license = "MIT"
repository = "https://github.com/yuki/router"
keywords = ["http", "router"]

[dependencies]
"@yuki/colors" = "^2.1.0"
```

Every package installs once, flat, into `neyuki_packages/<user>/<package>/`, so all requirements on a package must agree on one version. `neyuki.lock` records the exact version and SHA-256 checksum of each one. Installs keep the locked versions while they still fit the manifest, download only what changed, refuse an archive whose checksum differs from the lockfile, and remove packages that are no longer needed. `--frozen` fails instead of changing the lockfile, for CI.

To publish, create an account at neyuki.cc, confirm your email, create an API token on the account page and run `neyuki pkg login`. `publish` uploads every file in the project except hidden files, `neyuki_packages/`, `target/`, `node_modules/`, `neyuki.lock` and what `.neyukiignore` lists (one glob per line), up to 10 MB compressed (40 MB for the publishers of the official native packages, which ship one library per target); a `README.md` becomes the package page.

#### Owners and organizations

Each package has a list of owners who may publish new versions, yank them and change the list. Whoever first publishes a package under their username is its first owner. `neyuki pkg owner add @yuki/router kai` lets the user `kai` publish and yank it too, and `owner remove` takes that back; the last owner of a package under a username cannot be removed. Without a package name, `owner` uses the project's `neyuki.toml`. Owners can also be managed on the package's page at neyuki.cc.

An organization is a scope that a group of people share. `neyuki pkg org create tools` creates `@tools`, with you as its owner, and `neyuki pkg org add tools kai` adds `kai` as a member (`--owner` makes them an owner). Every member can publish and yank packages named `@tools/<package>`: set `name = "@tools/router"` in `neyuki.toml` and run `neyuki pkg publish`. Owners add and remove members and change their roles with `org role`; anyone can leave with `org remove <org> <their username>`, but an organization always keeps one owner. Organization owners can also add outside co-owners to one of its packages with `owner add`. Users and organizations share one set of names, and each organization has a page at `neyuki.cc/orgs/<name>` listing its members and packages.

People are added directly by username; they get an email if their address is confirmed. When the registry refuses a request, `neyuki pkg` prints its reason after `permission denied:` and names the account the token belongs to.

`NEYUKI_REGISTRY` points `neyuki pkg` at another registry, `NEYUKI_TOKEN` supplies a token (for CI), `NEYUKI_PATH` moves the global packages (default `~/.neyuki/packages`) and `NEYUKI_HOME` moves `~/.neyuki`, where `neyuki pkg login` keeps its token.

Directories placed by hand in `neyuki_packages/<name>/` still load with `require("<name>")`.

### Native packages

A package can ship prebuilt [native extensions](reference/ffi.md#native-extensions), one library per target, listed under `[native]`:

```toml
[native]
abi = 2                                         # extension ABI the libraries speak
x86_64-linux   = "native/x86_64-linux/libzlib.so"
aarch64-macos  = "native/aarch64-macos/libzlib.dylib"
x86_64-windows = "native/x86_64-windows/zlib.dll"
```

Targets are `<arch>-<os>` as [`ffi.target()`](reference/ffi.md#ffitarget-string) reports them (`x86_64-linux`, `aarch64-linux`, `x86_64-macos`, `aarch64-macos`, `x86_64-windows`, …), with `-musl` for musl Linux; `<arch>-linux-gnu` also matches glibc Linux. `require("@pkg/user/package/native")` loads the library for the running target and returns its functions, as `ffi.loadExtension` does; `require("@pkg/user/package")` does the same when the package has no Neyuki entry file, so a package can be native only or wrap its library in Neyuki code. Loading fails with a clear message when the package was built for an `abi` this runtime does not speak (it loads every ABI from 1 up to [`ffi.abiVersion`](reference/ffi.md#ffiabiversion-int)) or has no library for the target, and `neyuki pkg install` warns about both. `publish` refuses a `[native]` section whose libraries are missing from the package.

All targets travel in one archive, so the lockfile checksum covers every library. `neyuki build` bundles only the library its runtime loads: the running executable's target, or with `--runtime` the target read from that executable's header (both architectures of a universal macOS binary, and both the glibc and musl library for a statically linked Linux one). A runtime it cannot read gets every library. A built app writes its target's library to `~/.neyuki/native-cache/<hash>/` the first time it loads it, because the OS cannot load a library from inside the executable.

Native code runs with the process's full rights. Under `--sandbox`, loading a native package needs `--allow-ffi` like `ffi.loadExtension` does, and a restricted `--allow-ffi=<dir>` must contain the library.

## Memory and limits

Memory is managed by reference counting with a cycle collector, so most values are freed the moment they become unreachable and cycles are reclaimed in the background. `collectgarbage` controls it, `__gc` runs finalizers and `__mode` makes tables weak. Native builds have a [collector of their own](#garbage-collection-in-native-builds).

A few limits keep one script from exhausting the machine: integers are capped at 2^20 bits, `string.rep` at 100 MiB, `json.encode`, `toml.encode` and `csv.encode` at 64 MiB of output, nesting at 120 levels, and a table passed to a native library function at a million values.

### Sandbox permissions and limits

Running with `--sandbox` denies host capabilities by default; individual `--allow-*` flags grant scoped access:

- **`--allow-read` / `--allow-write`**: Existing directory prefixes and symlinks are canonicalized before prefix checks so symlinks inside an allow-listed directory cannot escape to paths outside it; symlink resolution is capped at 16 hops and fails closed on loops or deeper chains. `os.dataDir`, `os.configDir` and `os.cacheDir` validate `appName` as a single directory name and check both `--allow-read` and `--allow-write` against the resolved path before creating or returning it. Native packages ask the same checks through the extension API; `@nyk/sql`, for one, checks SQLite file names after SQLite's own `file:` URI decoding and limits `ATTACH DATABASE` and `VACUUM INTO` to allowed files.
- **`--allow-run`**: When restricted to an allow-list, shell command strings (`os.run("...")` / `os.spawn("...")` routed through `sh -c` or `cmd /C`) are rejected to prevent shell metacharacter injection; scripts must pass the array form (`{ program, arg1, ... }`). Allow-list entries containing paths compare canonicalized full paths rather than basenames. Under an allow-list the program is resolved before spawning (bare names on the parent's `PATH`, path specs against the current directory) and the absolute path is executed, so `options.env.PATH` and `options.cwd` cannot redirect an allowed name to another binary; a bare name not found on the parent's `PATH` is an error. `options.cwd` also requires `--allow-read` for the target directory. Subprocesses inherit the host environment (plus any `options.env` overrides; `--allow-env` only gates `os.getenv`), and under a restricted `--allow-run` allow-list `options.env` blocks loader, shell and runtime-injection variables (such as `LD_*`, `DYLD_*`, `PATH`, `BASH_ENV`, `PYTHON*`, `NODE_*`, `GIT_SSH_COMMAND`, `GIT_CONFIG_*` and `HTTP_PROXY`), while ordinary variables such as `EDITOR`, `PAGER`, `NO_PROXY` and `GIT_AUTHOR_NAME` remain allowed.
- **`--allow-net`**: Hostname allow-lists are checked against the unresolved hostname/URL before DNS resolution (an allow-listed hostname resolves to whatever IP address DNS returns), and HTTP redirects are checked against `--allow-net` on every hop before connecting. Non-host targets must match explicit rules when restricted: `unix:<path>` (or an explicit socket path) for Unix domain sockets, `pipe:<name>` (or pipe name) for Windows named pipes (normalized and restricted to `\\.\pipe\<name>`, rejecting device paths, UNC paths and `..` segments), and the bind address (such as `0.0.0.0:8080`) for local listeners. `os.singleInstance` validates `appName` like `os.dataDir` and checks `--allow-net` against its resolved Unix socket path or Windows named pipe.
- **`--allow-ffi`**: Controls native library loading (`ffi.open`, `ffi.loadExtension`, and `require` of [native packages](#native-packages)). Under an allow-list a library must be an existing file inside it, given by path and loaded by its resolved absolute path; search-path names (`libc.so.6`) and `ffi.open(nil)` (the host process) need unrestricted `--allow-ffi`. Any non-denied policy permits the checked in-process `ffi.alloc` / `ffi.free` / `ffi.read` / `ffi.write` / `ffi.readCString`, and `ffi.alloc` counts toward `--max-memory`. The unchecked `ffi.readUnsafe` / `ffi.writeUnsafe` / `ffi.readCStringUnsafe` can touch any process memory (including the permission set), so they need unrestricted `--allow-ffi`.
- **OS secret store**: `os.protect` and `os.unprotect` access the shared per-user OS keychain or DPAPI key, which cannot be scoped to a directory, so they require unrestricted permissions (`--allow-all`).
- **`--timeout` / `--max-instructions` / `--max-memory`**: Execution deadlines and instruction budgets are **best-effort**, polled at bytecode dispatch / trap intervals and backward jumps (including `while`, `repeat ... until`, numeric `for` and generic `for` loops), and do not preempt inside long-running native calls (such as `string.rep` or blocking network/SQL calls).

## Platform notes

The runtime is a single executable with nothing else to install, apart from OpenSSL (`libssl`) on Linux, and it runs headless. TLS for `@neyuki/http` and `@neyuki/net` uses the operating system's own library (SChannel, Secure Transport or OpenSSL).

Neyuki builds for 64-bit targets only. A value is one NaN-boxed 64-bit word with heap pointers in its low 48 bits, so 32-bit targets (`wasm32`, `i686`, `armv7`) and Android on aarch64, whose heap pointers carry a tag in the top byte, fail to compile with an error saying so.

The `threaded` Cargo feature, on by default, switches the bytecode interpreter to one where every opcode handler tail-calls the next. Rust does not guarantee those tail calls, so the feature only takes effect in optimized builds (`opt-level` 2 or 3) without debug assertions on x86_64 and aarch64 Linux and macOS, where they compile to jumps; any other build, Windows included, keeps the loop interpreter. On Windows the calling convention passes only four arguments in registers, so the handlers' six-argument tail calls cannot become jumps. On those platforms the release binaries and `cargo install neyuki` get it; elsewhere they run the loop interpreter. `neyuki version --verbose` shows which one a binary runs. `--no-default-features` keeps the loop interpreter everywhere, and a crate that embeds Neyuki as a library inherits the feature, so it sets `default-features = false` to opt out. With a hook or the debugger active, the loop interpreter runs either way.
