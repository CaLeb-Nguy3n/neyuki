//! What `neyuki build --native` shows while and after it builds, in the
//! style of `zig build --summary all`: a live `[n/N] step` line on a
//! terminal, then the build as a tree of steps, each with its status, what
//! it did and how long it took.
//!
//! ```text
//! Build Summary: 6/6 steps succeeded
//! install game success
//! └─ link game success 1.2 MiB 41ms
//!    ├─ compile game.o success clang -O2 380ms
//!    │  └─ emit LLVM IR success x86_64-pc-linux-gnu, 57 functions, 210 KiB 9ms
//!    │     ├─ resolve modules success 3 modules 6ms
//!    │     │  ├─ main.nyk 12 functions
//!    │     │  └─ @neyuki/fs bundled, 41 functions
//!    │     └─ embed assets success 1 file, 88 KiB
//!    │        └─ assets/boom.wav 88 KiB
//!    └─ runtime success libnyk_rt.a
//! ```
//!
//! Everything goes to stderr, so the build's own output stays clean.

use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

/// How a step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Success,
    Failure,
    /// It needs a step that failed.
    TransitiveFailure,
    /// It did not run because the build stopped first.
    Skipped,
}

impl Status {
    fn word(self) -> &'static str {
        match self {
            Status::Success => "success",
            Status::Failure => "failure",
            Status::TransitiveFailure => "transitive failure",
            Status::Skipped => "skipped",
        }
    }

    fn color(self) -> &'static str {
        match self {
            Status::Success => "\x1b[32m",
            Status::Failure | Status::TransitiveFailure => "\x1b[31m",
            Status::Skipped => "\x1b[33m",
        }
    }
}

/// A node of the summary tree: a step of the build, or (without a status)
/// a note under one, such as a module it compiled.
#[derive(Clone, Debug)]
pub struct Node {
    pub name: String,
    /// `None` for a note.
    pub status: Option<Status>,
    pub detail: String,
    pub time: Option<Duration>,
    pub children: Vec<Node>,
}

impl Node {
    /// A step that has not run (yet).
    pub fn step(name: impl Into<String>) -> Node {
        Node {
            name: name.into(),
            status: Some(Status::Skipped),
            detail: String::new(),
            time: None,
            children: Vec::new(),
        }
    }

    /// A note: a line under a step without a status of its own.
    pub fn note(name: impl Into<String>, detail: impl Into<String>) -> Node {
        Node {
            name: name.into(),
            status: None,
            detail: detail.into(),
            time: None,
            children: Vec::new(),
        }
    }

    pub fn with_children(mut self, children: Vec<Node>) -> Node {
        self.children = children;
        self
    }

    /// Marks every step above a failure as a transitive failure, the way
    /// zig does: a step fails when anything it needs failed.
    pub fn propagate_failures(&mut self) -> bool {
        let mut failed = false;
        for child in &mut self.children {
            failed |= child.propagate_failures();
        }
        if failed && self.status != Some(Status::Failure) && self.status.is_some() {
            self.status = Some(Status::TransitiveFailure);
        }
        failed || self.status == Some(Status::Failure)
    }

    /// `(succeeded, failed, total)` among the steps of the tree.
    fn counts(&self) -> (usize, usize, usize) {
        let mut counts = match self.status {
            Some(Status::Success) => (1, 0, 1),
            Some(Status::Failure) => (0, 1, 1),
            Some(_) => (0, 0, 1),
            None => (0, 0, 0),
        };
        for child in &self.children {
            let (s, f, t) = child.counts();
            counts = (counts.0 + s, counts.1 + f, counts.2 + t);
        }
        counts
    }
}

/// `d` the way zig prints durations: `850us`, `12ms`, `1.4s`.
pub fn format_duration(d: Duration) -> String {
    let micros = d.as_micros();
    if micros < 1000 {
        format!("{}us", micros)
    } else if micros < 1_000_000 {
        format!("{}ms", micros / 1000)
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

/// `bytes` as `512 B`, `88 KiB` or `1.2 MiB`.
pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{} KiB", bytes.div_ceil(1024))
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Renders `root` as the summary text. `color` adds ANSI colors.
pub fn render(root: &Node, color: bool) -> String {
    let (succeeded, failed, total) = root.counts();
    let paint = |code: &str, text: &str| {
        if color {
            format!("{}{}\x1b[0m", code, text)
        } else {
            text.to_string()
        }
    };
    let mut out = format!(
        "{} {}/{} steps succeeded",
        paint("\x1b[1m", "Build Summary:"),
        succeeded,
        total
    );
    if failed > 0 {
        out.push_str(&format!("; {} failed", failed));
    }
    out.push('\n');
    render_node(root, "", "", &mut out, &paint);
    out
}

fn render_node(
    node: &Node,
    lead: &str,
    child_lead: &str,
    out: &mut String,
    paint: &dyn Fn(&str, &str) -> String,
) {
    out.push_str(lead);
    out.push_str(&node.name);
    if let Some(status) = node.status {
        out.push(' ');
        out.push_str(&paint(status.color(), status.word()));
    }
    let mut extra = node.detail.clone();
    if let Some(time) = node.time {
        if !extra.is_empty() {
            extra.push(' ');
        }
        extra.push_str(&format_duration(time));
    }
    if !extra.is_empty() {
        out.push(' ');
        out.push_str(&paint("\x1b[2m", &extra));
    }
    out.push('\n');
    let n = node.children.len();
    for (i, child) in node.children.iter().enumerate() {
        let last = i + 1 == n;
        let branch = if last { "└─ " } else { "├─ " };
        let carry = if last { "   " } else { "│  " };
        render_node(
            child,
            &format!("{}{}", child_lead, branch),
            &format!("{}{}", child_lead, carry),
            out,
            paint,
        );
    }
}

/// When the summary is printed (`--summary`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SummaryMode {
    /// Always.
    #[default]
    All,
    /// Only when the build fails.
    Failures,
    None,
}

impl SummaryMode {
    pub fn parse(text: &str) -> Option<SummaryMode> {
        match text {
            "all" => Some(SummaryMode::All),
            "failures" => Some(SummaryMode::Failures),
            "none" => Some(SummaryMode::None),
            _ => None,
        }
    }
}

/// The live `[n/N] step` line, shown on a terminal only.
pub struct Progress {
    total: usize,
    done: usize,
    live: bool,
    color: bool,
}

impl Progress {
    pub fn new(total: usize, enabled: bool) -> Progress {
        let tty = std::io::stderr().is_terminal();
        Progress {
            total,
            done: 0,
            live: enabled && tty,
            color: tty && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
        }
    }

    /// Whether the summary is colored.
    pub fn color(&self) -> bool {
        self.color
    }

    /// Runs one step, showing it while it runs, and records its outcome,
    /// time and detail in `node`. `f` returns the step's detail text.
    pub fn run<T>(
        &mut self,
        node: &mut Node,
        f: impl FnOnce() -> Result<(T, String), String>,
    ) -> Result<T, String> {
        self.done += 1;
        if self.live {
            let mut err = std::io::stderr().lock();
            let _ = write!(
                err,
                "\r\x1b[2K[{}/{}] {}...",
                self.done, self.total, node.name
            );
            let _ = err.flush();
        }
        let start = Instant::now();
        let result = f();
        node.time = Some(start.elapsed());
        match result {
            Ok((value, detail)) => {
                node.status = Some(Status::Success);
                node.detail = detail;
                Ok(value)
            }
            Err(err) => {
                node.status = Some(Status::Failure);
                Err(err)
            }
        }
    }

    /// Clears the live line.
    pub fn finish(&self) {
        if self.live {
            let mut err = std::io::stderr().lock();
            let _ = write!(err, "\r\x1b[2K");
            let _ = err.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(name: &str, detail: &str) -> Node {
        let mut node = Node::step(name);
        node.status = Some(Status::Success);
        node.detail = detail.to_string();
        node
    }

    #[test]
    fn test_render_draws_a_tree_with_counts() {
        let mut root =
            done("install app", "").with_children(vec![done("link app", "1 KiB").with_children(
                vec![
                done("compile app.o", "clang -O2")
                    .with_children(vec![Node::note("main.nyk", "2 functions")]),
                done("runtime", "libnyk_rt.a"),
            ],
            )]);
        root.children[0].time = Some(Duration::from_millis(41));
        assert_eq!(
            render(&root, false),
            concat!(
                "Build Summary: 4/4 steps succeeded\n",
                "install app success\n",
                "└─ link app success 1 KiB 41ms\n",
                "   ├─ compile app.o success clang -O2\n",
                "   │  └─ main.nyk 2 functions\n",
                "   └─ runtime success libnyk_rt.a\n",
            )
        );
    }

    #[test]
    fn test_a_failure_fails_the_steps_that_need_it() {
        let mut failed = Node::step("compile app.o");
        failed.status = Some(Status::Failure);
        let mut root = done("install app", "")
            .with_children(vec![done("link app", "").with_children(vec![failed])]);
        root.children[0].children.push(Node::step("runtime"));
        assert!(root.propagate_failures());
        assert_eq!(root.status, Some(Status::TransitiveFailure));
        assert_eq!(root.children[0].status, Some(Status::TransitiveFailure));
        assert_eq!(root.children[0].children[1].status, Some(Status::Skipped));
        let text = render(&root, false);
        assert!(text.starts_with("Build Summary: 0/4 steps succeeded; 1 failed\n"));
        assert!(text.contains("compile app.o failure"));
        assert!(text.contains("runtime skipped"));
    }

    #[test]
    fn test_durations_and_sizes() {
        assert_eq!(format_duration(Duration::from_micros(850)), "850us");
        assert_eq!(format_duration(Duration::from_millis(12)), "12ms");
        assert_eq!(format_duration(Duration::from_millis(1400)), "1.4s");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(90_000), "88 KiB");
        assert_eq!(format_size(1_300_000), "1.2 MiB");
    }
}
