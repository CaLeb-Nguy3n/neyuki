//! Generator of random, well-formed, terminating, deterministic programs for
//! the VM-vs-native differential fuzzer.
//!
//! Every loop is bounded, nothing reads input or the clock, and tables are
//! only iterated as arrays (hash order is not specified). The only output is
//! `print`. Two profiles:
//!
//! - edges (default): integer, float and bignum edge values, and operators
//!   that may fail (`//` and `%` by zero, bit operations on floats), which
//!   run under `pcall` (its error text is never printed, only whether there
//!   was one). Integer overflow into bignums is left in.
//! - conservative (`NEYUKI_FUZZ_DIFF_EDGES=0`): small numbers kept below 1000
//!   by `%`, and no operation that can fail or overflow.

use rand::RngExt;
use rand::rngs::StdRng;

const SAFE_INTS: &[&str] = &[
    "0", "1", "2", "3", "5", "7", "10", "42", "100", "-1", "-3", "-7",
];
/// Integers that fit 64 bits, so bit operations accept them.
const EDGE_I64: &[&str] = &[
    "2147483647",
    "-2147483648",
    "4294967296",
    "9007199254740993",
    "9223372036854775807",
    "(-9223372036854775807 - 1)",
    "0x7fffffffffffffff",
    "0xff",
    "65536",
];
const EDGE_BIG: &[&str] = &["9223372036854775808", "(2 ^ 70)"];
const SAFE_FLOATS: &[&str] = &["0.5", "1.5", "-2.25", "3.0", "0.125", "100.0"];
const EDGE_FLOATS: &[&str] = &[
    "1e308",
    "-0.0",
    "1e-320",
    "math.huge",
    "(0 / 0)",
    "(2 ^ 53)",
    "(2 ^ 63)",
    "(2 ^ 64)",
    "0.1",
];
const STRINGS: &[&str] = &[
    "\"\"",
    "\"a\"",
    "\"abc\"",
    "\"10\"",
    "\"hello world\"",
    "\"h\\u{e9}llo\"",
    "\"x\\ty\"",
    "\"  pad  \"",
];
const COMPARES: &[&str] = &["==", "!=", "<", "<=", ">", ">="];

/// What a program needs before its first statement.
const PREAMBLE: &str = "\
struct Pt {
    x,
    y = 0,
}
function Pt:sum() return self.x + self.y end
function Pt:__add(o) return Pt { x = self.x + o.x, y = self.y + o.y } end
enum Shape { Circle(r), Rect(w, h), Empty }
";

pub struct Gen<'a> {
    rng: &'a mut StdRng,
    edges: bool,
    /// Whether the expression being built runs under `pcall`, so it may use
    /// operations that can fail.
    risky: bool,
    out: String,
    nums: Vec<String>,
    ints: Vec<String>,
    strs: Vec<String>,
    tbls: Vec<String>,
    recs: Vec<String>,
    funcs: Vec<String>,
    pts: Vec<String>,
    shapes: Vec<String>,
    next: usize,
    depth: usize,
    in_loop: bool,
}

/// The profile chosen by `NEYUKI_FUZZ_DIFF_EDGES` (on unless it is `0`).
pub fn edges_enabled() -> bool {
    !matches!(std::env::var("NEYUKI_FUZZ_DIFF_EDGES").as_deref(), Ok("0"))
}

pub fn generate_program(rng: &mut StdRng, edges: bool) -> String {
    let mut g = Gen {
        rng,
        edges,
        risky: false,
        out: String::from(PREAMBLE),
        nums: Vec::new(),
        ints: Vec::new(),
        strs: Vec::new(),
        tbls: Vec::new(),
        recs: Vec::new(),
        funcs: Vec::new(),
        pts: Vec::new(),
        shapes: Vec::new(),
        next: 0,
        depth: 0,
        in_loop: false,
    };
    let n = g.rng.random_range(6..24);
    for _ in 0..n {
        g.statement();
    }
    if g.rng.random_ratio(1, 12) {
        let fail = g.pick(&[
            "error(\"boom\")\n",
            "local function bad(t) return t.x.y end\nbad({})\n",
            "local zd = 0\nprint(1 // zd)\n",
            "error({ code = 1 })\n",
        ]);
        g.out.push_str(fail);
        g.out.push_str("print(\"unreachable\")\n");
    }
    g.out
}

impl Gen<'_> {
    fn pick(&mut self, items: &[&'static str]) -> &'static str {
        items[self.rng.random_range(0..items.len())]
    }

    fn index(&mut self, len: usize) -> usize {
        self.rng.random_range(0..len)
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{}{}", prefix, self.next)
    }

    fn line(&mut self, text: &str) {
        self.out.push_str(text);
        self.out.push('\n');
    }

    /// The conservative profile keeps every stored number small.
    fn bound(&self, e: String) -> String {
        if self.edges {
            e
        } else {
            format!("(({}) % 1000)", e)
        }
    }

    // ---- expressions ----

    fn int_leaf(&mut self) -> String {
        match self.rng.random_range(0..5) {
            0 if !self.ints.is_empty() => {
                let i = self.index(self.ints.len());
                self.ints[i].clone()
            }
            1 if !self.tbls.is_empty() => {
                let i = self.index(self.tbls.len());
                format!("#{}", self.tbls[i])
            }
            2 if self.edges => self.pick(EDGE_I64).to_string(),
            _ => self.pick(SAFE_INTS).to_string(),
        }
    }

    fn num_leaf(&mut self) -> String {
        match self.rng.random_range(0..9) {
            0 | 1 if !self.nums.is_empty() => {
                let i = self.index(self.nums.len());
                self.nums[i].clone()
            }
            2 if !self.recs.is_empty() => {
                let i = self.index(self.recs.len());
                let f = self.pick(&["a", "b"]);
                format!("{}.{}", self.recs[i], f)
            }
            3 if !self.pts.is_empty() => {
                let i = self.index(self.pts.len());
                let f = self.pick(&["x", "y"]);
                format!("{}.{}", self.pts[i], f)
            }
            4 if self.edges => match self.rng.random_range(0..4) {
                0 => self.pick(EDGE_FLOATS).to_string(),
                1 => self.pick(EDGE_BIG).to_string(),
                _ => self.pick(EDGE_I64).to_string(),
            },
            5 => self.pick(SAFE_FLOATS).to_string(),
            _ => self.pick(SAFE_INTS).to_string(),
        }
    }

    fn num(&mut self, d: usize) -> String {
        if d == 0 || self.rng.random_ratio(1, 4) {
            return self.num_leaf();
        }
        match self.rng.random_range(0..13) {
            0..=3 => {
                let (a, b) = (self.num(d - 1), self.num(d - 1));
                let op = self.pick(&["+", "-", "*"]);
                format!("({} {} {})", a, op, b)
            }
            4 => {
                let (a, b) = (self.num(d - 1), self.num(d - 1));
                if self.edges && self.risky {
                    let op = self.pick(&["/", "//", "%", "^"]);
                    format!("({} {} {})", a, op, b)
                } else if self.edges {
                    let op = self.pick(&["/", "^"]);
                    format!("({} {} {})", a, op, b)
                } else {
                    // The divisor is at least 1.
                    let op = self.pick(&["/", "//", "%"]);
                    format!("({} {} ({} * {} + 1))", a, op, b, b)
                }
            }
            5 => {
                if self.edges && self.risky && self.rng.random_bool(0.3) {
                    let (x, y) = (self.num(d - 1), self.num(d - 1));
                    let op = self.pick(&["&", "|", "~", "<<", ">>", "<<<", ">>>"]);
                    return format!("({} {} {})", x, op, y);
                }
                let (a, b) = (self.int_leaf(), self.int_leaf());
                let ops: &[&'static str] = if self.edges {
                    &["&", "|", "~", "<<", ">>", "<<<", ">>>"]
                } else {
                    &["&", "|", "~"]
                };
                let op = self.pick(ops);
                format!("({} {} {})", a, op, b)
            }
            6 => format!("(-({}))", self.num(d - 1)),
            7 => format!("(#{})", self.str(d - 1)),
            8 if !self.funcs.is_empty() => {
                let i = self.index(self.funcs.len());
                let arg = self.num(d - 1);
                format!("{}({})", self.funcs[i], arg)
            }
            9 => {
                if self.rng.random_bool(0.5) {
                    let f = self.pick(&["math.abs", "math.floor", "math.ceil"]);
                    format!("{}({})", f, self.num(d - 1))
                } else {
                    let f = self.pick(&["math.max", "math.min"]);
                    let (a, b) = (self.num(d - 1), self.num(d - 1));
                    format!("{}({}, {})", f, a, b)
                }
            }
            10 => {
                let c = self.cond(d - 1);
                let (a, b) = (self.num(d - 1), self.num(d - 1));
                format!("(if {} then {} else {})", c, a, b)
            }
            11 if !self.tbls.is_empty() => {
                let i = self.index(self.tbls.len());
                let k = self.int_leaf();
                format!("({}[{}] ?? 0)", self.tbls[i], k)
            }
            12 if !self.shapes.is_empty() => {
                let i = self.index(self.shapes.len());
                let s = self.shapes[i].clone();
                let circle = self.pick(&["r * 2", "r + 1", "r - 3"]);
                let rect = self.pick(&["w + h", "w * h", "w - h"]);
                format!(
                    "(match {} {{\ncase Shape.Circle(r): {}\ncase Shape.Rect(w, h): {}\ncase Shape.Empty: 0\n}})",
                    s, circle, rect
                )
            }
            _ => self.num_leaf(),
        }
    }

    fn cond(&mut self, d: usize) -> String {
        match self.rng.random_range(0..6) {
            0..=2 => {
                let op = self.pick(COMPARES);
                let (a, b) = (self.num(d), self.num(d));
                format!("({} {} {})", a, op, b)
            }
            3 => {
                let op = self.pick(COMPARES);
                let (a, b) = (self.str(d), self.str(d));
                format!("({} {} {})", a, op, b)
            }
            4 if d > 0 => {
                let op = self.pick(&["and", "or"]);
                let (a, b) = (self.cond(d - 1), self.cond(d - 1));
                format!("({} {} {})", a, op, b)
            }
            5 if d > 0 => format!("(not {})", self.cond(d - 1)),
            _ => self.pick(&["true", "false"]).to_string(),
        }
    }

    fn str(&mut self, d: usize) -> String {
        if d == 0 || self.rng.random_ratio(1, 3) {
            if !self.strs.is_empty() && self.rng.random_bool(0.5) {
                let i = self.index(self.strs.len());
                return self.strs[i].clone();
            }
            return self.pick(STRINGS).to_string();
        }
        match self.rng.random_range(0..9) {
            0 | 1 => {
                let (a, b) = (self.str(d - 1), self.str(d - 1));
                format!("({} .. {})", a, b)
            }
            2 => {
                let (a, b) = (self.str(d - 1), self.num(d - 1));
                format!("({} .. {})", a, b)
            }
            3 => {
                let f = self.pick(&["string.upper", "string.lower", "string.reverse"]);
                format!("{}({})", f, self.str(d - 1))
            }
            4 => {
                let (i, j) = (self.rng.random_range(-3..4), self.rng.random_range(-3..6));
                format!("string.sub({}, {}, {})", self.str(d - 1), i, j)
            }
            5 => {
                let n = self.rng.random_range(0..4);
                format!("string.rep({}, {})", self.str(d - 1), n)
            }
            6 => format!("tostring({})", self.num(d - 1)),
            7 => {
                // Interpolation holes stay simple: no nested template or
                // string literal inside the braces.
                let (a, b) = (self.num_leaf(), self.nums_or_zero());
                format!("`<{{{}}}|{{{}}}>`", a, b)
            }
            8 if !self.tbls.is_empty() => {
                let i = self.index(self.tbls.len());
                format!("table.concat({}, \",\")", self.tbls[i])
            }
            _ => self.pick(STRINGS).to_string(),
        }
    }

    fn nums_or_zero(&mut self) -> String {
        if self.nums.is_empty() {
            "0".to_string()
        } else {
            let i = self.index(self.nums.len());
            self.nums[i].clone()
        }
    }

    // ---- statements ----

    fn block(&mut self, count: usize) {
        let marks = (
            self.nums.len(),
            self.ints.len(),
            self.strs.len(),
            self.tbls.len(),
            self.recs.len(),
            self.funcs.len(),
            self.pts.len(),
            self.shapes.len(),
        );
        self.depth += 1;
        for _ in 0..count {
            self.statement();
        }
        self.depth -= 1;
        self.nums.truncate(marks.0);
        self.ints.truncate(marks.1);
        self.strs.truncate(marks.2);
        self.tbls.truncate(marks.3);
        self.recs.truncate(marks.4);
        self.funcs.truncate(marks.5);
        self.pts.truncate(marks.6);
        self.shapes.truncate(marks.7);
    }

    /// Decides whether the next statement runs under `pcall`, which lets its
    /// expressions use operations that can fail.
    fn begin_guarded(&mut self) -> bool {
        let guarded = self.edges && self.rng.random_ratio(2, 3);
        self.risky = guarded;
        guarded
    }

    /// Emits `stmt`, under `pcall` if `guarded`, then prints `shown`.
    fn assign(&mut self, guarded: bool, stmt: String, shown: &str) {
        self.risky = false;
        if guarded {
            let ok = self.fresh("ok");
            self.line(&format!("local {} = pcall(function() {} end)", ok, stmt));
            self.line(&format!("print({}, {})", ok, shown));
        } else {
            self.line(&stmt);
            self.line(&format!("print({})", shown));
        }
    }

    /// A compound assignment operator, those that can fail only if `guarded`.
    fn compound_op(&mut self, guarded: bool) -> &'static str {
        if !self.edges {
            self.pick(&["+=", "-="])
        } else if guarded {
            self.pick(&["+=", "-=", "*=", "/=", "//=", "%=", "^="])
        } else {
            self.pick(&["+=", "-=", "*=", "/=", "^="])
        }
    }

    fn statement(&mut self) {
        let nested = self.depth < 3;
        match self.rng.random_range(0..22) {
            0 | 1 => {
                let v = self.fresh("v");
                let guarded = self.begin_guarded();
                let e = self.num(3);
                let e = self.bound(e);
                self.line(&format!("local {} = 0", v));
                self.assign(guarded, format!("{} = {}", v, e), &v);
                self.nums.push(v);
            }
            2 | 3 if !self.nums.is_empty() => {
                let i = self.index(self.nums.len());
                let v = self.nums[i].clone();
                if self.ints.contains(&v) {
                    return;
                }
                let guarded = self.begin_guarded();
                let e = self.num(2);
                let e = if self.edges { e } else { self.bound(e) };
                let op = self.compound_op(guarded);
                self.assign(guarded, format!("{} {} {}", v, op, e), &v);
            }
            4 => {
                let v = self.fresh("s");
                let e = self.str(3);
                self.line(&format!("local {} = {}", v, e));
                self.line(&format!("print({})", v));
                self.strs.push(v);
            }
            5 if !self.strs.is_empty() => {
                let i = self.index(self.strs.len());
                let v = self.strs[i].clone();
                let e = if self.rng.random_bool(0.5) {
                    self.str(1)
                } else {
                    let n = self.num(1);
                    self.bound(n)
                };
                self.line(&format!("{} ..= {}", v, e));
                self.line(&format!("print({}, #{})", v, v));
            }
            6 => {
                let t = self.fresh("t");
                let n = self.rng.random_range(0..5);
                let mut items = Vec::new();
                for _ in 0..n {
                    let e = self.num(2);
                    items.push(self.bound(e));
                }
                self.line(&format!("local {} = {{{}}}", t, items.join(", ")));
                self.line(&format!("print(#{}, {}[1])", t, t));
                self.tbls.push(t);
            }
            7 if !self.tbls.is_empty() && !self.in_loop => {
                let i = self.index(self.tbls.len());
                let t = self.tbls[i].clone();
                let e = self.num(2);
                let e = self.bound(e);
                match self.rng.random_range(0..5) {
                    0 => self.line(&format!("{}[#{} + 1] = {}", t, t, e)),
                    1 => self.line(&format!("table.insert({}, {})", t, e)),
                    2 => {
                        let k = self.rng.random_range(1..4);
                        self.line(&format!("if #{} >= {} then {}[{}] = {} end", t, k, t, k, e));
                    }
                    3 => self.line(&format!("table.sort({})", t)),
                    _ => self.line(&format!(
                        "table.sort({}, function(a, b) return a > b end)",
                        t
                    )),
                }
                self.line(&format!("print(#{}, {}[1], {}[#{}])", t, t, t, t));
            }
            8 => {
                if self.recs.is_empty() || self.rng.random_bool(0.3) {
                    let r = self.fresh("r");
                    let (a, b) = (self.num(2), self.num(2));
                    let (a, b) = (self.bound(a), self.bound(b));
                    self.line(&format!("local {} = {{ a = {}, b = {} }}", r, a, b));
                    self.line(&format!("print({}.a, {}.b)", r, r));
                    self.recs.push(r);
                } else {
                    let i = self.index(self.recs.len());
                    let r = self.recs[i].clone();
                    let f = self.pick(&["a", "b"]);
                    let guarded = self.begin_guarded();
                    let e = self.num(2);
                    let e = if self.edges { e } else { self.bound(e) };
                    let op = self.compound_op(guarded);
                    self.assign(
                        guarded,
                        format!("{}.{} {} {}", r, f, op, e),
                        &format!("{}.{}", r, f),
                    );
                }
            }
            9 if nested && !self.in_loop => {
                let f = self.fresh("f");
                let p = self.fresh("p");
                self.line(&format!("local function {}({})", f, p));
                self.nums.push(p.clone());
                let n = self.rng.random_range(0..3);
                self.block(n);
                let e = self.num(3);
                let e = self.bound(e);
                self.line(&format!("return {}\nend", e));
                self.nums.retain(|x| *x != p);
                self.funcs.push(f.clone());
                let arg = self.num(1);
                self.line(&format!("print({}({}))", f, arg));
            }
            10 if !self.in_loop => {
                let m = self.fresh("mk");
                let f = self.fresh("f");
                let start = self.pick(SAFE_INTS);
                self.line(&format!(
                    "local function {}() local c = {} return function(d) c += d return c end end",
                    m, start
                ));
                self.line(&format!("local {} = {}()", f, m));
                self.funcs.push(f.clone());
                let a = self.num(1);
                let a = self.bound(a);
                self.line(&format!("print({}({}), {}(1))", f, a, f));
            }
            11 | 12 => {
                let a = self.num(3);
                let b = self.str(2);
                let c = self.cond(2);
                self.line(&format!("print({}, {}, {})", a, b, c));
            }
            13 if nested => {
                let c = self.cond(2);
                self.line(&format!("if {} then", c));
                let n = self.rng.random_range(1..4);
                self.block(n);
                if self.rng.random_bool(0.6) {
                    self.line("else");
                    let n = self.rng.random_range(0..3);
                    self.block(n);
                }
                self.line("end");
            }
            14 if nested => {
                let i = self.fresh("i");
                let (lo, hi) = (self.rng.random_range(-2..3), self.rng.random_range(0..7));
                let step = self.pick(&["", ", 1", ", 2", ", -1"]);
                self.line(&format!("for {} = {}, {}{} do", i, lo, hi, step));
                self.nums.push(i.clone());
                self.ints.push(i);
                self.loop_body();
                self.nums.pop();
                self.ints.pop();
                self.line("end");
            }
            15 if nested => {
                let w = self.fresh("w");
                let k = self.rng.random_range(0..6);
                self.line(&format!("local {} = 0", w));
                self.line(&format!("while {} < {} do", w, k));
                self.line(&format!("{} += 1", w));
                self.nums.push(w.clone());
                self.ints.push(w);
                self.loop_body();
                self.nums.pop();
                self.ints.pop();
                self.line("end");
            }
            16 if !self.tbls.is_empty() => {
                let i = self.index(self.tbls.len());
                let t = self.tbls[i].clone();
                let acc = self.fresh("acc");
                let x = self.fresh("x");
                let op = self.pick(&["+=", "-="]);
                self.line(&format!("local {} = 0", acc));
                self.line(&format!(
                    "for _, {} in {} do {} {} {} end",
                    x, t, acc, op, x
                ));
                self.line(&format!("print({})", acc));
                self.nums.push(acc);
            }
            17 if !self.in_loop => {
                let p = self.fresh("pt");
                let (a, b) = (self.num(2), self.num(2));
                let (a, b) = (self.bound(a), self.bound(b));
                if self.rng.random_bool(0.5) {
                    self.line(&format!("local {} = Pt {{ x = {}, y = {} }}", p, a, b));
                } else {
                    self.line(&format!("local {} = Pt.new({}, {})", p, a, b));
                }
                self.line(&format!("print({}, {}:sum())", p, p));
                self.pts.push(p);
            }
            18 if !self.pts.is_empty() => {
                let i = self.index(self.pts.len());
                let p = self.pts[i].clone();
                if !self.in_loop && self.rng.random_bool(0.4) {
                    let j = self.index(self.pts.len());
                    let q = self.pts[j].clone();
                    let r = self.fresh("pt");
                    self.line(&format!("local {} = {} + {}", r, p, q));
                    self.line(&format!("print({})", r));
                    self.pts.push(r);
                } else {
                    let f = self.pick(&["x", "y"]);
                    let guarded = self.begin_guarded();
                    let e = self.num(2);
                    let e = if self.edges { e } else { self.bound(e) };
                    let op = self.compound_op(guarded);
                    self.assign(
                        guarded,
                        format!("{}.{} {} {}", p, f, op, e),
                        &format!("{}.{}", p, f),
                    );
                }
            }
            19 if !self.in_loop => {
                let s = self.fresh("sh");
                let e = match self.rng.random_range(0..3) {
                    0 => {
                        let a = self.num(1);
                        format!("Shape.Circle({})", self.bound(a))
                    }
                    1 => {
                        let (a, b) = (self.num(1), self.num(1));
                        format!("Shape.Rect({}, {})", self.bound(a), self.bound(b))
                    }
                    _ => "Shape.Empty".to_string(),
                };
                self.line(&format!("local {} = {}", s, e));
                self.shapes.push(s);
            }
            20 if !self.shapes.is_empty() => {
                let i = self.index(self.shapes.len());
                let s = self.shapes[i].clone();
                self.line(&format!("match {} {{", s));
                self.line("case Shape.Circle(r) if r > 3: print(\"big\", r)");
                self.line("case Shape.Circle(r): print(\"circle\", r)");
                self.line("case Shape.Rect(w, h): print(\"rect\", w * h)");
                self.line("case Shape.Empty: print(\"empty\")");
                self.line("}");
            }
            21 if self.in_loop => {
                let c = self.cond(1);
                let k = self.pick(&["break", "continue"]);
                self.line(&format!("if {} then {} end", c, k));
            }
            _ => {
                let e = self.num(2);
                self.line(&format!("print({})", e));
            }
        }
    }

    fn loop_body(&mut self) {
        let was = self.in_loop;
        self.in_loop = true;
        let n = self.rng.random_range(1..4);
        self.block(n);
        self.in_loop = was;
    }
}
