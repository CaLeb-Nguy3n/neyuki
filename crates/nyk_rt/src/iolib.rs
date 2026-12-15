//! The natives the bundled `@neyuki/io` module is written on (`__io_write`,
//! `__io_read_line`, ...), ported from the VM's `src/vm/libs/io.rs`.
//!
//! The generated `print` writes to stdout through C stdio, so `__io_write`
//! to stdout does too (keeping the two in order), and stderr is written
//! after flushing it.

use std::io::{self, BufRead, IsTerminal, Read, Write};

use crate::args::{arg, bool_arg, number, text_arg};
use crate::{NykVal, fflush, write_stdout};

type Res = Result<Vec<NykVal>, String>;

fn io_error(action: &str, stream: &str, err: io::Error) -> String {
    format!("cannot {} {}: {}", action, stream, err)
}

fn check_output(stream: &str) -> Result<(), String> {
    match stream {
        "stdout" | "stderr" => Ok(()),
        _ => Err(format!(
            "invalid output stream `{}` (expected stdout or stderr)",
            stream
        )),
    }
}

fn flush_stdout() {
    // SAFETY: `fflush(NULL)` flushes every open C output stream.
    unsafe { fflush(std::ptr::null_mut()) };
}

pub(crate) fn write(args: &[NykVal]) -> Res {
    let stream = text_arg(args, 0, "stream")?;
    let data = crate::args::str_arg(args, 1, "text")?;
    check_output(&stream)?;
    if stream == "stdout" {
        write_stdout(data);
    } else {
        flush_stdout();
        io::stderr()
            .write_all(data)
            .map_err(|err| io_error("write to", &stream, err))?;
    }
    Ok(vec![NykVal::NIL])
}

pub(crate) fn flush(args: &[NykVal]) -> Res {
    let stream = text_arg(args, 0, "stream")?;
    check_output(&stream)?;
    flush_stdout();
    io::stderr()
        .flush()
        .map_err(|err| io_error("flush", &stream, err))?;
    Ok(vec![NykVal::NIL])
}

pub(crate) fn isatty(args: &[NykVal]) -> Res {
    let stream = text_arg(args, 0, "stream")?;
    let is_terminal = match stream.as_str() {
        "stdin" => io::stdin().is_terminal(),
        "stdout" => io::stdout().is_terminal(),
        "stderr" => io::stderr().is_terminal(),
        _ => {
            return Err(format!(
                "invalid stream `{}` (expected stdin, stdout or stderr)",
                stream
            ));
        }
    };
    Ok(vec![NykVal::bool(is_terminal)])
}

/// Output written so far should be visible before the program waits for
/// input, as a prompt.
fn before_read() {
    flush_stdout();
}

pub(crate) fn read_line(args: &[NykVal]) -> Res {
    let keep_newline = bool_arg(args, 0, "keepNewline")?;
    before_read();
    let mut line = String::new();
    let read = io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|err| io_error("read", "stdin", err))?;
    if read == 0 {
        return Ok(vec![NykVal::NIL]);
    }
    if !keep_newline && line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    Ok(vec![NykVal::string(line.as_bytes())])
}

pub(crate) fn read_all(_args: &[NykVal]) -> Res {
    before_read();
    let mut text = String::new();
    io::stdin()
        .lock()
        .read_to_string(&mut text)
        .map_err(|err| io_error("read", "stdin", err))?;
    Ok(vec![NykVal::string(text.as_bytes())])
}

pub(crate) fn read_chars(args: &[NykVal]) -> Res {
    let count = number(arg(args, 0)).ok_or_else(|| "count must be a number".to_string())?;
    if count < 0.0 || count.fract() != 0.0 {
        return Err("count must be a non-negative integer".to_string());
    }
    let count = count as usize;
    before_read();
    let stdin = io::stdin();
    let mut stdin = stdin.lock();
    if count == 0 {
        let buffer = stdin
            .fill_buf()
            .map_err(|err| io_error("read", "stdin", err))?;
        return Ok(vec![if buffer.is_empty() {
            NykVal::NIL
        } else {
            NykVal::static_str(c"")
        }]);
    }
    let mut text = String::new();
    let mut read = 0usize;
    let mut pending: Vec<u8> = Vec::new();
    let mut bytes = stdin.bytes();
    while read < count {
        match bytes.next() {
            Some(Ok(byte)) => {
                pending.push(byte);
                if let Ok(chunk) = std::str::from_utf8(&pending) {
                    text.push_str(chunk);
                    pending.clear();
                    read += 1;
                } else if pending.len() >= 4 {
                    return Err("stdin is not valid UTF-8".to_string());
                }
            }
            Some(Err(err)) => return Err(io_error("read", "stdin", err)),
            None => break,
        }
    }
    if !pending.is_empty() {
        return Err("stdin is not valid UTF-8".to_string());
    }
    if text.is_empty() {
        return Ok(vec![NykVal::NIL]);
    }
    Ok(vec![NykVal::string(text.as_bytes())])
}

pub(crate) fn read_number(_args: &[NykVal]) -> Res {
    before_read();
    let stdin = io::stdin();
    let mut stdin = stdin.lock();
    let mut token: Vec<u8> = Vec::new();
    loop {
        let buffer = stdin
            .fill_buf()
            .map_err(|err| io_error("read", "stdin", err))?;
        if buffer.is_empty() {
            break;
        }
        let mut consumed = 0;
        let mut done = false;
        for &byte in buffer {
            consumed += 1;
            if byte.is_ascii_whitespace() {
                if !token.is_empty() {
                    done = true;
                    break;
                }
            } else {
                token.push(byte);
            }
        }
        stdin.consume(consumed);
        if done {
            break;
        }
    }
    if token.is_empty() {
        return Ok(vec![NykVal::NIL]);
    }
    let token = String::from_utf8_lossy(&token).replace('_', "");
    let integer = if let Some(hex) = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).ok().map(|v| v as i64)
    } else if let Some(bin) = token
        .strip_prefix("0b")
        .or_else(|| token.strip_prefix("0B"))
    {
        u64::from_str_radix(bin, 2).ok().map(|v| v as i64)
    } else {
        token.parse::<i64>().ok()
    };
    Ok(vec![if let Some(value) = integer {
        NykVal::int(value)
    } else if let Ok(value) = token.parse::<f64>() {
        NykVal::float(value)
    } else {
        NykVal::NIL
    }])
}
