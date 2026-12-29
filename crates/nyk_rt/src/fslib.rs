//! The natives the bundled `@neyuki/fs` module is written on (`__fs_read`,
//! `__fs_list`, ...), ported from the VM's `src/vm/libs/fs.rs`, and the
//! assets embedded in the executable.
//!
//! `neyuki build --native` embeds a project's assets (`[app] assets` in
//! neyuki.toml, `assets/` by default) in the executable, as `neyuki build`
//! bundles them, and registers each with [`__nyk_asset`] before the entry
//! script runs. Like the VM's app bundle, an embedded file shadows the disk:
//! `fs.read("assets/level.txt")` and `fs.readBuffer("assets/boom.wav")`
//! read the copy inside the executable wherever it runs from, its
//! directories list and exist, and writing to it is an error. Paths are
//! matched after the bundle's normalization (`./assets//a.wav` and
//! `assets\a.wav` are `assets/a.wav`). Everything else is the real
//! filesystem. Native builds have no permission sandbox.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, c_char};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use crate::args::{arg, array, bool_arg, set_field, str_arg, table_of, text_arg};
use crate::bufferlib::{bytes as buffer_bytes, new_buffer};
use crate::{NykVal, TAG_BUFFER, TAG_NIL, Table, background};

type Res = Result<Vec<NykVal>, String>;

/// The embedded assets, by normalized path.
#[derive(Default)]
struct Assets {
    files: BTreeMap<String, &'static [u8]>,
    dirs: BTreeSet<String>,
}

fn assets() -> &'static Mutex<Assets> {
    static ASSETS: OnceLock<Mutex<Assets>> = OnceLock::new();
    ASSETS.get_or_init(|| Mutex::new(Assets::default()))
}

fn with_assets<T>(f: impl FnOnce(&Assets) -> T) -> T {
    f(&assets().lock().unwrap_or_else(|p| p.into_inner()))
}

/// Normalizes a path inside the bundle, as `src/app/bundle.rs` does: `\`
/// and `/` both separate, empty and `.` components are dropped; empty,
/// absolute and `..` paths name nothing bundled.
fn normalize(path: &str) -> Option<String> {
    if path.is_empty() || path.contains('\0') || path.starts_with(['/', '\\']) {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return None,
            _ if part.contains(':') => return None,
            _ => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Registers the embedded asset `name` with its `len` bytes at `data`. The
/// generated `main` calls it for every asset before the entry script runs.
///
/// # Safety
///
/// `name` must be a NUL-terminated string and `data` point to `len` bytes
/// that live for the rest of the program.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_asset(name: *const c_char, data: *const u8, len: u64) {
    // SAFETY: guaranteed by the caller.
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
    let bytes: &'static [u8] = if len == 0 {
        &[]
    } else {
        // SAFETY: guaranteed by the caller.
        unsafe { std::slice::from_raw_parts(data, len as usize) }
    };
    let Some(path) = normalize(&name) else {
        return;
    };
    let mut assets = assets().lock().unwrap_or_else(|p| p.into_inner());
    let mut dir = path.as_str();
    while let Some((parent, _)) = dir.rsplit_once('/') {
        assets.dirs.insert(parent.to_string());
        dir = parent;
    }
    assets.files.insert(path, bytes);
}

pub(crate) enum Entry {
    File(&'static [u8]),
    Dir,
}

/// What `path` names among the assets.
pub(crate) fn entry(path: &str) -> Option<Entry> {
    let path = normalize(path)?;
    with_assets(|a| {
        a.files
            .get(&path)
            .map(|bytes| Entry::File(bytes))
            .or_else(|| a.dirs.contains(&path).then_some(Entry::Dir))
    })
}

pub(crate) fn embedded(path: &str) -> Option<&'static [u8]> {
    match entry(path)? {
        Entry::File(bytes) => Some(bytes),
        Entry::Dir => None,
    }
}

fn check_writable(path: &str) -> Result<(), String> {
    match entry(path) {
        Some(_) => Err(format!("`{}` is bundled with the app and read-only", path)),
        None => Ok(()),
    }
}

fn io_error(action: &str, path: &str, err: std::io::Error) -> String {
    format!("cannot {} `{}`: {}", action, path, err)
}

fn not_utf8(path: &str) -> String {
    io_error(
        "read",
        path,
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        ),
    )
}

pub(crate) fn open(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let mode = text_arg(args, 1, "mode")?;
    if mode != "r" {
        check_writable(&path)?;
    }
    let result = match mode.as_str() {
        "r" if embedded(&path).is_some() => Ok(()),
        "r" => fs::File::open(&path).map(drop),
        "w" => fs::File::create(&path).map(drop),
        "a" => OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .map(drop),
        _ => return Err(format!("invalid open mode `{}` (expected r, w or a)", mode)),
    };
    result.map_err(|err| io_error("open", &path, err))?;
    Ok(vec![NykVal::bool(true)])
}

pub(crate) fn read(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let bytes = match embedded(&path) {
        Some(bytes) => bytes.to_vec(),
        None => fs::read(&path).map_err(|err| io_error("read", &path, err))?,
    };
    if std::str::from_utf8(&bytes).is_err() {
        return Err(not_utf8(&path));
    }
    Ok(vec![NykVal::string(&bytes)])
}

pub(crate) fn read_buffer(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let bytes = match embedded(&path) {
        Some(bytes) => bytes.to_vec(),
        None => fs::read(&path).map_err(|err| io_error("read", &path, err))?,
    };
    Ok(vec![new_buffer(bytes)])
}

fn write_bytes(path: &str, data: &[u8], append: bool) -> Result<(), String> {
    let result = if append {
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .and_then(|mut file| file.write_all(data))
    } else {
        fs::write(path, data)
    };
    result.map_err(|err| io_error("write", path, err))
}

pub(crate) fn write(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let data = str_arg(args, 1, "text")?;
    let append = bool_arg(args, 2, "append")?;
    check_writable(&path)?;
    write_bytes(&path, data, append)?;
    Ok(vec![NykVal::NIL])
}

/// Buffers at least this large are written on a worker thread when called
/// inside a task, matching `src/vm/libs/fs.rs`.
const BACKGROUND_WRITE: usize = 1024 * 1024;

pub(crate) fn write_buffer(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let val = arg(args, 1);
    let data = match val.tag {
        // SAFETY: buffer values come from this runtime.
        TAG_BUFFER => unsafe { buffer_bytes(val) }.as_slice(),
        TAG_NIL => return Err("data must be provided".to_string()),
        _ => return Err(format!("data must be a buffer, got {}", val.type_name())),
    };
    let append = bool_arg(args, 2, "append")?;
    check_writable(&path)?;
    if data.len() < BACKGROUND_WRITE {
        write_bytes(&path, data, append)?;
        return Ok(vec![NykVal::NIL]);
    }
    let owned = data.to_vec();
    background::run(
        move || write_bytes(&path, &owned, append),
        |()| Ok(vec![NykVal::NIL]),
    )
}

pub(crate) fn exists(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    Ok(vec![NykVal::bool(
        entry(&path).is_some() || fs::metadata(&path).is_ok(),
    )])
}

pub(crate) fn remove(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let recursive = bool_arg(args, 1, "recursive")?;
    check_writable(&path)?;
    let metadata = fs::symlink_metadata(&path).map_err(|err| io_error("remove", &path, err))?;
    let result = if metadata.is_dir() && recursive {
        fs::remove_dir_all(&path)
    } else if metadata.is_dir() {
        fs::remove_dir(&path)
    } else {
        fs::remove_file(&path)
    };
    result.map_err(|err| io_error("remove", &path, err))?;
    Ok(vec![NykVal::NIL])
}

pub(crate) fn rename(args: &[NykVal]) -> Res {
    let from = text_arg(args, 0, "from")?;
    let to = text_arg(args, 1, "to")?;
    check_writable(&from)?;
    check_writable(&to)?;
    fs::rename(&from, &to)
        .map_err(|err| format!("cannot rename `{}` to `{}`: {}", from, to, err))?;
    Ok(vec![NykVal::NIL])
}

pub(crate) fn mkdir(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let recursive = bool_arg(args, 1, "recursive")?;
    check_writable(&path)?;
    let result = if recursive {
        fs::create_dir_all(&path)
    } else {
        fs::create_dir(&path)
    };
    result.map_err(|err| io_error("create directory", &path, err))?;
    Ok(vec![NykVal::NIL])
}

fn strings(names: impl IntoIterator<Item = String>) -> NykVal {
    array(
        names
            .into_iter()
            .map(|n| NykVal::string(n.as_bytes()))
            .collect(),
    )
}

pub(crate) fn list(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    if let Some(dir) = normalize(&path)
        && let Some(names) = with_assets(|a| {
            a.dirs.contains(&dir).then(|| {
                let prefix = format!("{}/", dir);
                a.files
                    .keys()
                    .chain(a.dirs.iter())
                    .filter_map(|c| c.strip_prefix(&prefix))
                    .filter(|rest| !rest.contains('/'))
                    .map(str::to_string)
                    .collect::<BTreeSet<String>>()
            })
        })
    {
        return Ok(vec![strings(names)]);
    }
    let mut names = Vec::new();
    for item in fs::read_dir(&path).map_err(|err| io_error("list", &path, err))? {
        let item = item.map_err(|err| io_error("list", &path, err))?;
        names.push(item.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(vec![strings(names)])
}

pub(crate) fn isdir(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    if let Some(e) = entry(&path) {
        return Ok(vec![NykVal::bool(matches!(e, Entry::Dir))]);
    }
    Ok(vec![NykVal::bool(
        fs::metadata(&path).is_ok_and(|m| m.is_dir()),
    )])
}

/// `(from, to)`: copies a file, replacing `to`, and returns the bytes
/// copied. Copying an embedded asset out writes it to disk.
pub(crate) fn copy(args: &[NykVal]) -> Res {
    let from = text_arg(args, 0, "from")?;
    let to = text_arg(args, 1, "to")?;
    check_writable(&to)?;
    let fail = |err: std::io::Error| format!("cannot copy `{}` to `{}`: {}", from, to, err);
    if let Some(bytes) = embedded(&from) {
        fs::write(&to, bytes).map_err(fail)?;
        return Ok(vec![NykVal::int(bytes.len() as i64)]);
    }
    let n = fs::copy(&from, &to).map_err(fail)?;
    Ok(vec![NykVal::int(n as i64)])
}

fn epoch_seconds(time: std::io::Result<std::time::SystemTime>) -> NykVal {
    time.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(NykVal::NIL, |since| NykVal::float(since.as_secs_f64()))
}

pub(crate) fn info(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let mut table = Table::default();
    if let Some(e) = entry(&path) {
        let (size, is_dir) = match e {
            Entry::File(bytes) => (bytes.len() as i64, false),
            Entry::Dir => (0, true),
        };
        set_field(&mut table, c"size", NykVal::int(size));
        set_field(&mut table, c"isDir", NykVal::bool(is_dir));
        set_field(&mut table, c"isFile", NykVal::bool(!is_dir));
        set_field(&mut table, c"isSymlink", NykVal::bool(false));
        set_field(&mut table, c"readonly", NykVal::bool(true));
        set_field(&mut table, c"bundled", NykVal::bool(true));
    } else {
        let Ok(m) = fs::metadata(&path) else {
            return Ok(vec![NykVal::NIL]);
        };
        let is_symlink = fs::symlink_metadata(&path).is_ok_and(|sm| sm.file_type().is_symlink());
        set_field(&mut table, c"size", NykVal::int(m.len() as i64));
        set_field(&mut table, c"isDir", NykVal::bool(m.is_dir()));
        set_field(&mut table, c"isFile", NykVal::bool(m.is_file()));
        set_field(&mut table, c"isSymlink", NykVal::bool(is_symlink));
        set_field(
            &mut table,
            c"readonly",
            NykVal::bool(m.permissions().readonly()),
        );
        set_field(&mut table, c"modified", epoch_seconds(m.modified()));
        set_field(&mut table, c"created", epoch_seconds(m.created()));
    }
    table.frozen = true;
    Ok(vec![table_of(table)])
}

pub(crate) fn cwd(_args: &[NykVal]) -> Res {
    let dir = std::env::current_dir()
        .map_err(|err| format!("cannot read the working directory: {}", err))?;
    Ok(vec![NykVal::string(dir.to_string_lossy().as_bytes())])
}

pub(crate) fn absolute(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let abs = std::path::absolute(&path).map_err(|err| io_error("resolve", &path, err))?;
    Ok(vec![NykVal::string(abs.to_string_lossy().as_bytes())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assets_shadow_the_disk_and_list_as_directories() {
        let data: &'static [u8] = b"RIFF\x00wav";
        // SAFETY: valid name and data that live forever.
        unsafe {
            __nyk_asset(
                c"./sounds\\boom.wav".as_ptr(),
                data.as_ptr(),
                data.len() as u64,
            )
        };
        assert!(matches!(entry("sounds/boom.wav"), Some(Entry::File(b)) if b == data));
        assert!(matches!(entry("sounds"), Some(Entry::Dir)));
        assert!(entry("../sounds/boom.wav").is_none());
        assert!(check_writable("sounds//boom.wav").is_err());
        let path = NykVal::string(b"sounds/boom.wav");
        let buf = read_buffer(&[path]).unwrap()[0];
        // SAFETY: a buffer of this runtime.
        assert_eq!(unsafe { crate::bufferlib::bytes(buf) }.as_slice(), data);
        // Not UTF-8 (the NUL is fine, 0xFF is not) for `read`:
        let bad: &'static [u8] = b"\xff";
        // SAFETY: as above.
        unsafe { __nyk_asset(c"bad.txt".as_ptr(), bad.as_ptr(), 1) };
        assert!(read(&[NykVal::string(b"bad.txt")]).is_err());
    }
}
