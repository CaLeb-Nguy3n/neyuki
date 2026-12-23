//! Native CSV reading and writing backing `@neyuki/csv`, ported from the VM's
//! `src/vm/libs/csv.rs`.

use std::collections::{BTreeSet, HashSet};

use crate::args::{array, bool_arg, bytes_of, str_arg, table_arg, table_of};
use crate::{
    NykVal, TAG_BIGINT, TAG_BOOL, TAG_FLOAT, TAG_INT, TAG_NIL, TAG_STRING, TAG_TABLE, Table,
    to_text,
};

type Res = Result<Vec<NykVal>, String>;

/// The longest text `encode` produces, as for `json.encode`.
const MAX_OUTPUT: usize = 64 * 1024 * 1024;

fn utf8_arg(args: &[NykVal], index: usize, name: &str) -> Result<&'static str, String> {
    let bytes = str_arg(args, index, name)?;
    std::str::from_utf8(bytes).map_err(|_| format!("{} must be valid UTF-8", name))
}

fn delimiter_arg(args: &[NykVal], index: usize) -> Result<u8, String> {
    let delimiter = utf8_arg(args, index, "delimiter")?;
    match delimiter.as_bytes() {
        [b] if b.is_ascii() && !matches!(*b, b'"' | b'\r' | b'\n') => Ok(*b),
        _ => Err(
            "delimiter must be a single ASCII character other than a quote or a newline"
                .to_string(),
        ),
    }
}

/// A record and the line it starts on.
struct Record {
    line: usize,
    fields: Vec<String>,
}

/// Splits `text` into records.
fn parse(text: &str, delimiter: u8) -> Result<Vec<Record>, String> {
    let bytes = text.as_bytes();
    let slice = |start: usize, end: usize| text.get(start..end).unwrap_or_default();
    let mut pos = if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let mut records = Vec::new();
    let mut fields = Vec::new();
    let mut line = 1;
    let mut record_line = 1;
    let mut blank = true;
    loop {
        if bytes.get(pos) == Some(&b'"') {
            let start_line = line;
            pos += 1;
            let mut field = String::new();
            loop {
                let start = pos;
                while pos < bytes.len() && bytes[pos] != b'"' {
                    if bytes[pos] == b'\n' {
                        line += 1;
                    }
                    pos += 1;
                }
                field.push_str(slice(start, pos));
                if pos >= bytes.len() {
                    return Err(format!(
                        "invalid CSV: the quoted field starting on line {} is never closed",
                        start_line
                    ));
                }
                if bytes.get(pos + 1) == Some(&b'"') {
                    field.push('"');
                    pos += 2;
                } else {
                    pos += 1;
                    break;
                }
            }
            match bytes.get(pos) {
                None | Some(b'\n' | b'\r') => {}
                Some(b) if *b == delimiter => {}
                Some(_) => {
                    return Err(format!(
                        "invalid CSV at line {}: expected a delimiter or a line break after a closing quote",
                        line
                    ));
                }
            }
            fields.push(field);
            blank = false;
        } else {
            let start = pos;
            while pos < bytes.len()
                && !matches!(bytes[pos], b'\n' | b'\r')
                && bytes[pos] != delimiter
            {
                pos += 1;
            }
            if pos > start || !fields.is_empty() {
                blank = false;
            }
            fields.push(slice(start, pos).to_string());
        }
        match bytes.get(pos) {
            Some(b) if *b == delimiter => {
                pos += 1;
                blank = false;
            }
            None => {
                if !blank {
                    records.push(Record {
                        line: record_line,
                        fields: std::mem::take(&mut fields),
                    });
                }
                return Ok(records);
            }
            Some(_) => {
                if bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n') {
                    pos += 1;
                }
                pos += 1;
                line += 1;
                if blank {
                    fields.clear();
                } else {
                    records.push(Record {
                        line: record_line,
                        fields: std::mem::take(&mut fields),
                    });
                }
                blank = true;
                record_line = line;
                if pos >= bytes.len() {
                    return Ok(records);
                }
            }
        }
    }
}

/// `__csv_decode(text, delimiter, header)`: an array of records, each an
/// array of strings, or with `header` an array of tables keyed by the
/// names on the first line.
pub(crate) fn decode(args: &[NykVal]) -> Res {
    let text = utf8_arg(args, 0, "text")?;
    let delimiter = delimiter_arg(args, 1)?;
    let header = bool_arg(args, 2, "header")?;
    let records = parse(text, delimiter)?;
    let mut records = records.into_iter();
    if !header {
        let rows = records
            .map(|record| {
                array(
                    record
                        .fields
                        .into_iter()
                        .map(|f| NykVal::string(f.as_bytes()))
                        .collect(),
                )
            })
            .collect();
        return Ok(vec![array(rows)]);
    }
    let Some(names) = records.next() else {
        return Ok(vec![array(Vec::new())]);
    };
    let mut seen = HashSet::new();
    for name in &names.fields {
        if !seen.insert(name.as_str()) {
            return Err(format!(
                "invalid CSV at line {}: the column `{}` appears twice in the header",
                names.line, name
            ));
        }
    }
    let mut rows = Vec::new();
    for record in records {
        if record.fields.len() > names.fields.len() {
            return Err(format!(
                "invalid CSV at line {}: {} fields, but the header names {} columns",
                record.line,
                record.fields.len(),
                names.fields.len()
            ));
        }
        let mut row = Table::default();
        for (name, field) in names.fields.iter().zip(record.fields) {
            let _ = row.set(
                NykVal::string(name.as_bytes()),
                NykVal::string(field.as_bytes()),
            );
        }
        rows.push(table_of(row));
    }
    Ok(vec![array(rows)])
}

/// Whether a row is keyed by column names rather than an array.
fn is_keyed(row: &Table) -> bool {
    !row.hash.is_empty()
}

fn write_record(out: &mut String, cells: &[String], delimiter: u8, newline: &str) {
    let delimiter = delimiter as char;
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push(delimiter);
        }
        let quote =
            cell.contains(['"', '\r', '\n', delimiter]) || (cells.len() == 1 && cell.is_empty());
        if quote {
            out.push('"');
            out.push_str(&cell.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(cell);
        }
    }
    out.push_str(newline);
}

fn cell_text(value: NykVal, row: usize) -> Result<String, String> {
    match value.tag {
        TAG_NIL => Ok(String::new()),
        TAG_STRING => Ok(String::from_utf8_lossy(bytes_of(value).unwrap_or(&[])).into_owned()),
        TAG_BOOL | TAG_INT | TAG_FLOAT | TAG_BIGINT => {
            Ok(String::from_utf8_lossy(&to_text(value)).into_owned())
        }
        _ => Err(format!(
            "row {}: cannot write a {} as a CSV field",
            row,
            value.type_name()
        )),
    }
}

/// `__csv_encode(rows, delimiter, columns, header, newline)`.
pub(crate) fn encode(args: &[NykVal]) -> Res {
    let rows = table_arg(args, 0, "rows")?.array.clone();
    let delimiter = delimiter_arg(args, 1)?;
    let columns = match args.get(2) {
        None => None,
        Some(&v) if v.tag == TAG_NIL => None,
        Some(&v) if v.tag == TAG_TABLE => {
            // SAFETY: table values come from this runtime.
            let t = unsafe { &*(v.raw as usize as *const Table) };
            let mut names = Vec::new();
            for &value in &t.array {
                match bytes_of(value) {
                    Some(b) => names.push(String::from_utf8_lossy(b).into_owned()),
                    None => return Err("columns must be an array of strings".to_string()),
                }
            }
            Some(names)
        }
        Some(&other) => {
            return Err(format!(
                "columns must be an array of strings, got {}",
                other.type_name()
            ));
        }
    };
    let header = !matches!(args.get(3), Some(&v) if v.tag == TAG_BOOL && v.raw == 0);
    let newline = match args.get(4) {
        None => "\n".to_string(),
        Some(&v) if v.tag == TAG_NIL => "\n".to_string(),
        Some(&v) if matches!(bytes_of(v), Some(b"\n" | b"\r\n")) => {
            String::from_utf8_lossy(bytes_of(v).unwrap_or(b"\n")).into_owned()
        }
        _ => return Err("newline must be \"\\n\" or \"\\r\\n\"".to_string()),
    };

    let mut keyed = false;
    for (i, &row) in rows.iter().enumerate() {
        if row.tag == TAG_TABLE {
            // SAFETY: table values come from this runtime.
            let t = unsafe { &*(row.raw as usize as *const Table) };
            keyed |= is_keyed(t);
        } else {
            return Err(format!(
                "row {} must be a table, got {}",
                i + 1,
                row.type_name()
            ));
        }
    }
    let columns = match columns {
        Some(columns) => Some(columns),
        None if keyed => {
            let mut names = BTreeSet::new();
            for &row in &rows {
                if row.tag == TAG_TABLE {
                    // SAFETY: table values come from this runtime.
                    let t = unsafe { &*(row.raw as usize as *const Table) };
                    for &(k, _) in t.hash.values() {
                        if let Some(b) = bytes_of(k) {
                            names.insert(String::from_utf8_lossy(b).into_owned());
                        }
                    }
                }
            }
            Some(names.into_iter().collect())
        }
        None => None,
    };

    let mut out = String::new();
    if header && let Some(columns) = &columns {
        write_record(&mut out, columns, delimiter, &newline);
        if out.len() > MAX_OUTPUT {
            return Err(format!(
                "output exceeds the {} MiB limit",
                MAX_OUTPUT / (1024 * 1024)
            ));
        }
    }
    for (i, &row) in rows.iter().enumerate() {
        if row.tag != TAG_TABLE {
            continue;
        }
        // SAFETY: table values come from this runtime.
        let t = unsafe { &*(row.raw as usize as *const Table) };
        let values: Vec<NykVal> = match &columns {
            Some(columns) if is_keyed(t) => columns
                .iter()
                .map(|name| t.get(NykVal::string(name.as_bytes())))
                .collect(),
            _ => t.array.clone(),
        };
        let mut cells = Vec::with_capacity(values.len());
        for value in values {
            cells.push(cell_text(value, i + 1)?);
        }
        write_record(&mut out, &cells, delimiter, &newline);
        if out.len() > MAX_OUTPUT {
            return Err(format!(
                "output exceeds the {} MiB limit",
                MAX_OUTPUT / (1024 * 1024)
            ));
        }
    }
    Ok(vec![NykVal::string(out.as_bytes())])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(text: &str) -> Vec<Vec<String>> {
        parse(text, b',')
            .unwrap()
            .into_iter()
            .map(|record| record.fields)
            .collect()
    }

    #[test]
    fn quoted_fields_and_line_endings() {
        assert_eq!(
            fields("a,\"b,\"\"c\"\"\"\r\n\"x\ny\",\n\nlast"),
            vec![
                vec!["a".to_string(), "b,\"c\"".to_string()],
                vec!["x\ny".to_string(), String::new()],
                vec!["last".to_string()],
            ]
        );
        assert!(fields("").is_empty());
        assert_eq!(fields("\"\"\n").len(), 1);
    }

    #[test]
    fn rejects_malformed_quotes() {
        assert!(parse("\"open", b',').is_err());
        assert!(parse("\"a\"b,c", b',').is_err());
    }
}
