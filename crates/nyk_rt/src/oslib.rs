//! The `os` library of native builds, with the VM's behaviour and error
//! messages (`src/vm/libs/os.rs` and `src/vm/libs/os/storage.rs`).
//!
//! A native executable has no sandbox, so nothing here asks for a
//! permission. `os.run` and `os.sleep` block the program, while `os.spawn` and
//! `os.singleInstance` offload waits to the background worker pool. `os.protect`
//! and `os.unprotect` (the OS keychain) are not available yet: calling them is
//! an error.

use std::time::{SystemTime, UNIX_EPOCH};

use jiff::fmt::strtime::{BrokenDownTime, Config, PosixCustom};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{SignedDuration, Timestamp, Zoned, civil};

use crate::args::{arg, array, number, number_arg, set_field, table_of, text, text_arg};
use crate::{NykVal, TAG_BOOL, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table};

type Res = Result<Vec<NykVal>, String>;

/// Seconds since the Unix epoch.
fn since_epoch() -> std::time::Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// `os.clock()`: wall-clock time in seconds, as a float.
pub(crate) fn clock(_args: &[NykVal]) -> Res {
    Ok(vec![NykVal::float(since_epoch().as_secs_f64())])
}

/// The table argument at `index`, if it is one.
fn table_at(args: &[NykVal], index: usize) -> Option<&'static Table> {
    let val = arg(args, index);
    // SAFETY: table values come from this runtime.
    (val.tag == TAG_TABLE).then(|| unsafe { &*(val.raw as usize as *const Table) })
}

/// The field `name` of `table`.
fn field(table: &Table, name: &str) -> NykVal {
    table.get(NykVal::string(name.as_bytes()))
}

/// `time()` is the current time in whole seconds since the Unix epoch;
/// `time(t)` converts a local date table (`year`, `month`, `day`, and
/// optionally `hour` (default 12), `min` and `sec`) the same way, with
/// out-of-range fields carried over as in Lua (month 13 is next January).
pub(crate) fn time(args: &[NykVal]) -> Res {
    let Some(fields) = table_at(args, 0) else {
        let other = arg(args, 0);
        if other.tag != TAG_NIL {
            return Err(format!("t must be a table, got {}", other.type_name()));
        }
        return Ok(vec![NykVal::int(since_epoch().as_secs() as i64)]);
    };
    let get = |name: &str, default: Option<i64>| -> Result<i64, String> {
        let v = field(fields, name);
        match v.tag {
            TAG_NIL => default.ok_or_else(|| format!("field '{}' is missing", name)),
            TAG_INT => Ok(v.raw),
            TAG_FLOAT => {
                let f = f64::from_bits(v.raw as u64);
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    Ok(f as i64)
                } else {
                    Err(format!(
                        "field '{}' must be an integer, got {}",
                        name,
                        v.type_name()
                    ))
                }
            }
            _ => Err(format!(
                "field '{}' must be an integer, got {}",
                name,
                v.type_name()
            )),
        }
    };
    let (year, month, day) = (get("year", None)?, get("month", None)?, get("day", None)?);
    let (hour, min, sec) = (
        get("hour", Some(12))?,
        get("min", Some(0))?,
        get("sec", Some(0))?,
    );
    let months = year
        .checked_mul(12)
        .zip(month.checked_sub(1))
        .and_then(|(m, month)| m.checked_add(month))
        .ok_or("date is out of range")?;
    let first = i16::try_from(months.div_euclid(12))
        .ok()
        .and_then(|y| civil::Date::new(y, months.rem_euclid(12) as i8 + 1, 1).ok())
        .ok_or("date is out of range")?;
    let offset = day
        .checked_sub(1)
        .and_then(|d| d.checked_mul(86400))
        .zip(hour.checked_mul(3600))
        .zip(min.checked_mul(60))
        .and_then(|((d, h), m)| d.checked_add(h)?.checked_add(m)?.checked_add(sec));
    let naive = offset
        .and_then(|offset| {
            first
                .to_datetime(civil::Time::midnight())
                .checked_add(SignedDuration::from_secs(offset))
                .ok()
        })
        .ok_or("date is out of range")?;
    let local = TimeZone::system().to_ambiguous_timestamp(naive);
    if matches!(local.offset(), AmbiguousOffset::Gap { .. }) {
        return Err("that local time does not exist".to_string());
    }
    let local = local.earlier().map_err(|_| "date is out of range")?;
    Ok(vec![NykVal::int(local.as_second())])
}

/// A time as the table `date("*t")` returns.
fn date_table(time: &Zoned) -> NykVal {
    let mut table = Table::default();
    for (key, value) in [
        (c"year", i64::from(time.year())),
        (c"month", i64::from(time.month())),
        (c"day", i64::from(time.day())),
        (c"hour", i64::from(time.hour())),
        (c"min", i64::from(time.minute())),
        (c"sec", i64::from(time.second())),
        // Lua counts weekdays from Sunday = 1.
        (c"wday", i64::from(time.weekday().to_sunday_one_offset())),
        (c"yday", i64::from(time.day_of_year())),
    ] {
        set_field(&mut table, key, NykVal::int(value));
    }
    table_of(table)
}

/// `date(format?, time?)`: formats `time` (default now, in seconds since the
/// epoch) in local time with strftime codes (default "%c"). A leading "!"
/// uses UTC instead, and "*t" returns a table of the fields.
pub(crate) fn date(args: &[NykVal]) -> Res {
    let format_val = arg(args, 0);
    let format = match format_val.tag {
        TAG_NIL => "%c".to_string(),
        TAG_STRING => text_arg(args, 0, "format")?,
        _ => {
            return Err(format!(
                "format must be a string, got {}",
                format_val.type_name()
            ));
        }
    };
    let time_val = arg(args, 1);
    let seconds = match time_val.tag {
        TAG_NIL => None,
        _ => Some(
            number(time_val)
                .ok_or_else(|| format!("time must be a number, got {}", time_val.type_name()))?,
        ),
    };
    let timestamp = match seconds {
        None => Timestamp::now(),
        Some(seconds) => {
            let whole = seconds.floor();
            Some(seconds)
                .filter(|s| s.is_finite())
                .and_then(|_| Timestamp::new(whole as i64, ((seconds - whole) * 1e9) as i32).ok())
                .ok_or("time is out of range")?
        }
    };
    let (zone, format) = match format.strip_prefix('!') {
        Some(rest) => (TimeZone::UTC, rest),
        None => (TimeZone::system(), format.as_str()),
    };
    let time = timestamp.to_zoned(zone);
    if format == "*t" {
        return Ok(vec![date_table(&time)]);
    }
    let config = Config::new().custom(PosixCustom::new());
    let formatted = BrokenDownTime::from(&time)
        .to_string_with_config(&config, format)
        .map_err(|_| format!("invalid date format `{}`", format))?;
    Ok(vec![NykVal::string(formatted.as_bytes())])
}

/// `difftime(t2, t1)`: `t2 - t1` in seconds, as a float.
pub(crate) fn difftime(args: &[NykVal]) -> Res {
    let side = |index: usize| match args.get(index) {
        None => Err("os.difftime expects 2 arguments".to_string()),
        Some(&v) => number(v).ok_or_else(|| "os.difftime expects numbers".to_string()),
    };
    let (t2, t1) = (side(0)?, side(1)?);
    Ok(vec![NykVal::float(t2 - t1)])
}

/// `getenv(name)`: the value of an environment variable, or nil when it is
/// unset or not valid Unicode.
pub(crate) fn getenv(args: &[NykVal]) -> Res {
    let name = match args.first() {
        None => return Err("os.getenv expects variable name".to_string()),
        Some(v) if v.tag == TAG_STRING => text_arg(args, 0, "name")?,
        Some(_) => return Err("os.getenv expects string".to_string()),
    };
    Ok(vec![match std::env::var(name) {
        Ok(value) => NykVal::string(value.as_bytes()),
        Err(_) => NykVal::NIL,
    }])
}

/// `sleep(seconds)`: blocks the program for `seconds` (fractions allowed).
pub(crate) fn sleep(args: &[NykVal]) -> Res {
    let seconds = number_arg(args, 0, "seconds")?;
    if !seconds.is_finite() || seconds < 0.0 {
        return Err("seconds must be a non-negative number".to_string());
    }
    std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
    Ok(vec![])
}

/// `exit(code?)`: ends the process. `true` or nothing exits with 0, `false`
/// with 1 and an integer with that code. Output is flushed first.
pub(crate) fn exit(args: &[NykVal]) -> Res {
    let val = arg(args, 0);
    let code = match val.tag {
        TAG_NIL => 0,
        TAG_BOOL => i32::from(val.raw == 0),
        TAG_INT => i32::try_from(val.raw).map_err(|_| "exit code is out of range")?,
        _ => {
            return Err(format!(
                "code must be a boolean or an integer, got {}",
                val.type_name()
            ));
        }
    };
    crate::flush_all();
    std::process::exit(code)
}

/// `args()`: the command-line arguments after the executable, as a new
/// list of strings (the executable is what `neyuki run` takes the script
/// path for).
pub(crate) fn args(_args: &[NykVal]) -> Res {
    Ok(vec![array(
        std::env::args_os()
            .skip(1)
            .map(|a| text(a.to_string_lossy().as_bytes()))
            .collect(),
    )])
}

/// The string field `name` of an options table, if set.
fn string_field(table: &Table, name: &str) -> Result<Option<String>, String> {
    let v = field(table, name);
    match v.tag {
        TAG_NIL => Ok(None),
        TAG_STRING => Ok(Some(text_arg(&[v], 0, name)?)),
        _ => Err(format!("{} must be a string, got {}", name, v.type_name())),
    }
}

/// `run(command, options?)`: runs a program and waits for it. A string runs
/// through the system shell (`cmd /C` on Windows, `sh -c` elsewhere); a list
/// runs its first element with the rest as arguments, with no shell
/// involved. `options` may hold `cwd`, `env` (variables to add or override),
/// `stdin` (text to feed it) and `capture` (default true; false lets output
/// go straight to the terminal). Returns `{ ok, code, stdout, stderr }`.
pub(crate) fn run(args: &[NykVal]) -> Res {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let cmd = arg(args, 0);
    let mut command = match cmd.tag {
        TAG_STRING => {
            let line = text_arg(args, 0, "command")?;
            let mut command = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
            command
                .arg(if cfg!(windows) { "/C" } else { "-c" })
                .arg(line);
            command
        }
        TAG_TABLE => {
            let list = table_at(args, 0).ok_or("command must be provided")?;
            let mut parts = Vec::with_capacity(list.array.len());
            for (index, part) in list.array.iter().enumerate() {
                if part.tag != TAG_STRING {
                    return Err(format!(
                        "command[{}] must be a string, got {}",
                        index + 1,
                        part.type_name()
                    ));
                }
                parts.push(text_arg(&[*part], 0, "command")?);
            }
            let (program, rest) = parts.split_first().ok_or("command must not be empty")?;
            let mut command = Command::new(program);
            command.args(rest);
            command
        }
        TAG_NIL => return Err("command must be provided".to_string()),
        _ => {
            return Err(format!(
                "command must be a string or a list of strings, got {}",
                cmd.type_name()
            ));
        }
    };

    let mut capture = true;
    let mut input = None;
    let opts = arg(args, 1);
    match opts.tag {
        TAG_NIL => {}
        TAG_TABLE => {
            let options = table_at(args, 1).ok_or("options must be a table")?;
            if let Some(cwd) = string_field(options, "cwd")? {
                command.current_dir(cwd);
            }
            input = string_field(options, "stdin")?;
            let cap = field(options, "capture");
            match cap.tag {
                TAG_NIL => {}
                TAG_BOOL => capture = cap.raw != 0,
                _ => {
                    return Err(format!(
                        "capture must be a boolean, got {}",
                        cap.type_name()
                    ));
                }
            }
            let env = field(options, "env");
            match env.tag {
                TAG_NIL => {}
                TAG_TABLE => {
                    // SAFETY: table values come from this runtime.
                    let env = unsafe { &*(env.raw as usize as *const Table) };
                    let mut key = NykVal::NIL;
                    while let Ok(Some((k, v))) = env.next_entry(key) {
                        key = k;
                        // The VM keeps only string keys in a table's fields.
                        if k.tag != TAG_STRING {
                            continue;
                        }
                        let name = text_arg(&[k], 0, "env")?;
                        if v.tag != TAG_STRING {
                            return Err(format!(
                                "env.{} must be a string, got {}",
                                name,
                                v.type_name()
                            ));
                        }
                        command.env(&name, text_arg(&[v], 0, "env")?);
                    }
                }
                _ => return Err(format!("env must be a table, got {}", env.type_name())),
            }
        }
        _ => {
            return Err(format!("options must be a table, got {}", opts.type_name()));
        }
    }

    command.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::inherit()
    });
    if capture {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        // The child writes to the same terminal: what the program printed
        // so far must come first.
        crate::flush_all();
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("cannot run command: {}", err))?;
    if let Some(text) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        // Fed from a thread so a program that writes before reading all of
        // its input cannot deadlock against us.
        let bytes = text.into_bytes();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("cannot run command: {}", err))?;

    let mut result = Table::default();
    set_field(&mut result, c"ok", NykVal::bool(output.status.success()));
    set_field(
        &mut result,
        c"code",
        output
            .status
            .code()
            .map_or(NykVal::NIL, |c| NykVal::int(i64::from(c))),
    );
    set_field(&mut result, c"stdout", text(&output.stdout));
    set_field(&mut result, c"stderr", text(&output.stderr));
    Ok(vec![table_of(result)])
}

/// `app()`: `{ bundled = false }`. A native executable is not an app bundle
/// that `neyuki build` made, so it has no name, version or identifier.
pub(crate) fn app(_args: &[NykVal]) -> Res {
    let mut table = Table::default();
    set_field(&mut table, c"bundled", NykVal::bool(false));
    table.frozen = true;
    Ok(vec![table_of(table)])
}

// ---- per-user directories (src/vm/libs/os/storage.rs) ------------------------

#[derive(Clone, Copy)]
enum DirKind {
    Data,
    Config,
    Cache,
}

/// Rejects app names that would not stay a single directory below the base,
/// as the VM does.
pub(crate) fn check_app_name(name: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("appName {}, got '{}'", why, name.escape_debug()));
    if name.is_empty() {
        return Err("appName must not be empty".to_string());
    }
    if name == "." || name == ".." {
        return bad("must be a plain directory name");
    }
    if name.chars().any(|c| matches!(c, '/' | '\\')) {
        return bad("must not contain path separators");
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return bad("must not contain control characters or any of < > : \" | ? *");
    }
    if name.ends_with(['.', ' ']) || name.starts_with(' ') {
        return bad("must not start with a space or end with a space or dot");
    }
    if name.len() > 255 {
        return Err("appName must be at most 255 bytes".to_string());
    }
    Ok(())
}

/// The directory of `kind` for `app` on this platform.
fn app_dir(kind: DirKind, app: &str) -> Result<String, String> {
    check_app_name(app)?;
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let join = |base: &str, parts: &[&str]| {
        let mut path = base.trim_end_matches(['/', '\\']).to_string();
        for part in parts {
            path.push(sep);
            path.push_str(part);
        }
        path
    };
    let home = || var("HOME").ok_or("cannot find the home directory: HOME is not set");
    if cfg!(windows) {
        let (name, fallback) = match kind {
            DirKind::Data | DirKind::Config => ("APPDATA", "Roaming"),
            DirKind::Cache => ("LOCALAPPDATA", "Local"),
        };
        let base = match var(name) {
            Some(base) => base,
            None => match var("USERPROFILE") {
                Some(profile) => join(&profile, &["AppData", fallback]),
                None => {
                    return Err(format!(
                        "cannot find the application data directory: {} is not set",
                        name
                    ));
                }
            },
        };
        Ok(match kind {
            DirKind::Cache => join(&base, &[app, "cache"]),
            _ => join(&base, &[app]),
        })
    } else if cfg!(target_os = "macos") {
        let home = home()?;
        Ok(match kind {
            DirKind::Data | DirKind::Config => {
                join(&home, &["Library", "Application Support", app])
            }
            DirKind::Cache => join(&home, &["Library", "Caches", app]),
        })
    } else {
        let (name, fallback): (&str, &[&str]) = match kind {
            DirKind::Data => ("XDG_DATA_HOME", &[".local", "share"]),
            DirKind::Config => ("XDG_CONFIG_HOME", &[".config"]),
            DirKind::Cache => ("XDG_CACHE_HOME", &[".cache"]),
        };
        let base = match var(name).filter(|base| base.starts_with('/')) {
            Some(base) => base,
            None => join(&home()?, fallback),
        };
        Ok(join(&base, &[app]))
    }
}

/// Resolves the directory and creates it (with any missing parents).
fn ensure_dir(kind: DirKind, args: &[NykVal]) -> Res {
    let app = text_arg(args, 0, "appName")?;
    let path = app_dir(kind, &app)?;
    std::fs::create_dir_all(&path)
        .map_err(|err| format!("cannot create directory '{}': {}", path, err))?;
    Ok(vec![NykVal::string(path.as_bytes())])
}

/// `dataDir(appName)`: where an app keeps the files it owns.
pub(crate) fn data_dir(args: &[NykVal]) -> Res {
    ensure_dir(DirKind::Data, args)
}

/// `configDir(appName)`: where an app keeps its settings.
pub(crate) fn config_dir(args: &[NykVal]) -> Res {
    ensure_dir(DirKind::Config, args)
}

/// `cacheDir(appName)`: where an app keeps files it can rebuild.
pub(crate) fn cache_dir(args: &[NykVal]) -> Res {
    ensure_dir(DirKind::Cache, args)
}

// ---- not available yet ---------------------------------------------------------

pub(crate) fn spawn(args: &[NykVal]) -> Res {
    crate::netlib::os_spawn(args)
}

pub(crate) fn single_instance(args: &[NykVal]) -> Res {
    crate::single_instance::os_single_instance(args)
}

pub(crate) fn protect(_args: &[NykVal]) -> Res {
    Err("os.protect is not available in native builds yet".to_string())
}

pub(crate) fn unprotect(_args: &[NykVal]) -> Res {
    Err("os.unprotect is not available in native builds yet".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names_are_checked_like_the_vm() {
        assert!(check_app_name("my app").is_ok());
        assert!(check_app_name("").is_err());
        assert!(check_app_name("..").is_err());
        assert!(check_app_name("a/b").is_err());
        assert!(check_app_name("bad.").is_err());
    }

    #[test]
    fn date_formats_a_utc_time() {
        let out = date(&[NykVal::string(b"!%Y-%m-%d %H:%M:%S"), NykVal::int(86400)]).unwrap();
        assert_eq!(
            crate::args::bytes_of(out[0]),
            Some(&b"1970-01-02 00:00:00"[..])
        );
        assert!(date(&[NykVal::string(b"oops %")]).is_err());
    }

    #[test]
    fn time_rejects_extreme_fields_instead_of_overflowing() {
        for (month, day) in [(i64::MIN, 1), (1, i64::MIN)] {
            let mut fields = Table::default();
            crate::args::set_field(&mut fields, c"year", NykVal::int(2000));
            crate::args::set_field(&mut fields, c"month", NykVal::int(month));
            crate::args::set_field(&mut fields, c"day", NykVal::int(day));
            let fields = crate::args::table_of(fields);
            assert_eq!(time(&[fields]).unwrap_err(), "date is out of range");
        }
    }

    #[test]
    fn difftime_needs_two_numbers() {
        let out = difftime(&[NykVal::int(10), NykVal::float(2.5)]).unwrap();
        assert_eq!(number(out[0]), Some(7.5));
        assert_eq!(
            difftime(&[NykVal::int(1)]).unwrap_err(),
            "os.difftime expects 2 arguments"
        );
    }
}
