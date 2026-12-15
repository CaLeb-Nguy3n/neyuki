//! The natives the bundled `@neyuki/fs` module is written on (`__fs_read`,
//! `__fs_list`, ...), ported from the VM's `src/vm/libs/fs.rs`. Native
//! builds have no permission sandbox.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::time::UNIX_EPOCH;

use crate::args::{array, bool_arg, set_field, str_arg, table_of, text_arg};
use crate::bufferlib::new_buffer;
use crate::{NykVal, Table};

type Res = Result<Vec<NykVal>, String>;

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
    let result = match mode.as_str() {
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
    let bytes = fs::read(&path).map_err(|err| io_error("read", &path, err))?;
    if std::str::from_utf8(&bytes).is_err() {
        return Err(not_utf8(&path));
    }
    Ok(vec![NykVal::string(&bytes)])
}

pub(crate) fn read_buffer(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let bytes = fs::read(&path).map_err(|err| io_error("read", &path, err))?;
    Ok(vec![new_buffer(bytes)])
}

pub(crate) fn write(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let data = str_arg(args, 1, "text")?;
    let append = bool_arg(args, 2, "append")?;
    let result = if append {
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .and_then(|mut file| file.write_all(data))
    } else {
        fs::write(&path, data)
    };
    result.map_err(|err| io_error("write", &path, err))?;
    Ok(vec![NykVal::NIL])
}

pub(crate) fn exists(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    Ok(vec![NykVal::bool(fs::metadata(&path).is_ok())])
}

pub(crate) fn remove(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let recursive = bool_arg(args, 1, "recursive")?;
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
    fs::rename(&from, &to)
        .map_err(|err| format!("cannot rename `{}` to `{}`: {}", from, to, err))?;
    Ok(vec![NykVal::NIL])
}

pub(crate) fn mkdir(args: &[NykVal]) -> Res {
    let path = text_arg(args, 0, "path")?;
    let recursive = bool_arg(args, 1, "recursive")?;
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
    Ok(vec![NykVal::bool(
        fs::metadata(&path).is_ok_and(|m| m.is_dir()),
    )])
}

/// `(from, to)`: copies a file, replacing `to`, and returns the bytes
/// copied.
pub(crate) fn copy(args: &[NykVal]) -> Res {
    let from = text_arg(args, 0, "from")?;
    let to = text_arg(args, 1, "to")?;
    let fail = |err: std::io::Error| format!("cannot copy `{}` to `{}`: {}", from, to, err);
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
    let Ok(m) = fs::metadata(&path) else {
        return Ok(vec![NykVal::NIL]);
    };
    set_field(&mut table, c"size", NykVal::int(m.len() as i64));
    set_field(&mut table, c"isDir", NykVal::bool(m.is_dir()));
    set_field(&mut table, c"isFile", NykVal::bool(m.is_file()));
    set_field(
        &mut table,
        c"readonly",
        NykVal::bool(m.permissions().readonly()),
    );
    set_field(&mut table, c"modified", epoch_seconds(m.modified()));
    set_field(&mut table, c"created", epoch_seconds(m.created()));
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
