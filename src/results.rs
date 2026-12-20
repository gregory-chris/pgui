use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::io::{self, Write};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Column {
    pub name: String,
    pub oid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Snapshot {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Option<String>>>,
    pub tag: String,
    pub affected: Option<u64>,
    pub too_large: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Json,
}

impl Snapshot {
    pub fn json(&self) -> Result<String, String> {
        self.json_with_budget(16 * 1024 * 1024)
    }

    fn json_with_budget(&self, budget: usize) -> Result<String, String> {
        self.check_shape()?;
        let mut output = Preview {
            bytes: Vec::new(),
            budget,
        };
        self.write_json(&mut output).map_err(|error| {
            if error.kind() == io::ErrorKind::FileTooLarge {
                "Result is too large for JSON preview. Use Table or Download Results…".into()
            } else {
                error.to_string()
            }
        })?;
        String::from_utf8(output.bytes).map_err(|error| error.to_string())
    }

    pub fn export(&self, path: &Path, format: Format) -> Result<(), String> {
        self.check_shape()?;
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(directory)
            .map_err(|error| export_error("create a temporary file", path, &error))?;
        match format {
            Format::Csv => self
                .write_csv(temp.as_file_mut())
                .map_err(|error| export_error("write CSV", path, &error))?,
            Format::Json => {
                let mut writer = io::BufWriter::new(temp.as_file_mut());
                self.write_json(&mut writer)
                    .map_err(|error| export_error("write JSON", path, &error))?;
                writer
                    .flush()
                    .map_err(|error| export_error("finish writing", path, &error))?;
            }
        }
        temp.as_file()
            .sync_all()
            .map_err(|error| export_error("finish writing", path, &error))?;
        temp.persist(path)
            .map_err(|error| export_error("replace the destination", path, &error.error))?;
        Ok(())
    }

    pub(crate) fn check_shape(&self) -> Result<(), String> {
        if self.too_large {
            return Err("The result exceeded the display and download limit.".into());
        }
        let expected = self.columns.len();
        if let Some((index, row)) = self
            .rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.len() != expected)
        {
            return Err(format!(
                "Result row {} has {} cells; expected {expected}.",
                index + 1,
                row.len()
            ));
        }
        Ok(())
    }

    fn write_csv(&self, output: impl Write) -> Result<(), csv::Error> {
        if self.columns.is_empty() {
            return Ok(());
        }
        let mut writer = csv::Writer::from_writer(output);
        writer.write_record(self.columns.iter().map(|column| column.name.as_str()))?;
        for row in &self.rows {
            writer.write_record(row.iter().map(|cell| cell.as_deref().unwrap_or_default()))?;
        }
        writer.flush()?;
        Ok(())
    }

    fn write_json(&self, mut output: impl Write) -> io::Result<()> {
        let keys = json_keys(&self.columns);
        output.write_all(b"[")?;
        for (row_index, row) in self.rows.iter().enumerate() {
            output.write_all(if row_index == 0 { b"\n  {" } else { b",\n  {" })?;
            for (column_index, ((key, column), cell)) in
                keys.iter().zip(&self.columns).zip(row).enumerate()
            {
                output.write_all(if column_index == 0 {
                    b"\n    "
                } else {
                    b",\n    "
                })?;
                serde_json::to_writer(&mut output, key)?;
                output.write_all(b": ")?;
                let value = json_cell(column.oid, cell.as_deref()).map_err(|kind| {
                    io::Error::other(format!(
                        "Invalid PostgreSQL {kind} in result row {}, column {}.",
                        row_index + 1,
                        column_index + 1
                    ))
                })?;
                match value {
                    JsonCell::Null => output.write_all(b"null")?,
                    JsonCell::Boolean(value) => serde_json::to_writer(&mut output, &value)?,
                    JsonCell::Number(raw) => output.write_all(raw.get().as_bytes())?,
                    JsonCell::Json(raw) => write_pretty_json(&mut output, raw.get(), 2)?,
                    JsonCell::Text(value) => serde_json::to_writer(&mut output, value)?,
                }
            }
            output.write_all(if row.is_empty() { b"}" } else { b"\n  }" })?;
        }
        output.write_all(if self.rows.is_empty() { b"]" } else { b"\n]" })
    }
}

struct Preview {
    bytes: Vec<u8>,
    budget: usize,
}

impl Write for Preview {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.budget - self.bytes.len() {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge));
        }
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn export_error(action: &str, path: &Path, error: &impl std::fmt::Display) -> String {
    format!("Could not {action} for {}: {error}.", path.display())
}

fn json_keys(columns: &[Column]) -> Vec<String> {
    let original: HashSet<_> = columns.iter().map(|column| column.name.as_str()).collect();
    let mut next_suffix = HashMap::new();
    columns
        .iter()
        .map(|column| {
            let suffix = match next_suffix.entry(column.name.as_str()) {
                Entry::Vacant(entry) => {
                    entry.insert(2);
                    return column.name.clone();
                }
                Entry::Occupied(entry) => entry.into_mut(),
            };
            // A generated name's final numeric suffix identifies its original name.
            loop {
                let key = format!("{}_{suffix}", column.name);
                *suffix += 1;
                if !original.contains(key.as_str()) {
                    break key;
                }
            }
        })
        .collect()
}

enum JsonCell<'a> {
    Null,
    Boolean(bool),
    Number(&'a RawValue),
    Json(&'a RawValue),
    Text(&'a str),
}

fn json_cell(oid: u32, text: Option<&str>) -> Result<JsonCell<'_>, &'static str> {
    let Some(text) = text else {
        return Ok(JsonCell::Null);
    };
    match oid {
        // bool
        16 => match text {
            "t" => Ok(JsonCell::Boolean(true)),
            "f" => Ok(JsonCell::Boolean(false)),
            _ => Err("boolean"),
        },
        // int8, int2, int4, oid, float4, float8, numeric
        20 | 21 | 23 | 26 | 700 | 701 | 1700 => match text {
            "NaN" | "Infinity" | "-Infinity" => Ok(JsonCell::Text(text)),
            _ if text.starts_with(|c: char| c == '-' || c.is_ascii_digit()) => {
                serde_json::from_str::<&RawValue>(text)
                    .map(JsonCell::Number)
                    .map_err(|_| "number")
            }
            _ => Err("number"),
        },
        // json, jsonb
        114 | 3802 => serde_json::from_str::<&RawValue>(text)
            .map(JsonCell::Json)
            .map_err(|_| "JSON"),
        _ => Ok(JsonCell::Text(text)),
    }
}

pub fn pretty_cell_json(text: &str) -> Option<String> {
    let raw = serde_json::from_str::<&RawValue>(text).ok()?;
    let mut output = Vec::new();
    write_pretty_json(&mut output, raw.get(), 0).ok()?;
    String::from_utf8(output).ok()
}

fn write_pretty_json(mut output: impl Write, raw: &str, mut depth: usize) -> io::Result<()> {
    let mut bytes = raw.bytes().peekable();
    let mut quoted = false;
    let mut escaped = false;
    let is_space = |c: &u8| matches!(c, b' ' | b'\n' | b'\r' | b'\t');

    while let Some(c) = bytes.next() {
        if quoted {
            output.write_all(&[c])?;
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                quoted = false;
            }
            continue;
        }
        match c {
            b'"' => {
                quoted = true;
                output.write_all(&[c])?;
            }
            b'[' | b'{' => {
                output.write_all(&[c])?;
                while bytes.next_if(is_space).is_some() {}
                if let Some(close) = bytes.next_if_eq(&if c == b'[' { b']' } else { b'}' }) {
                    output.write_all(&[close])?;
                } else {
                    depth += 1;
                    indent(&mut output, depth)?;
                }
            }
            b']' | b'}' => {
                depth -= 1;
                indent(&mut output, depth)?;
                output.write_all(&[c])?;
            }
            b',' => {
                output.write_all(b",")?;
                indent(&mut output, depth)?;
            }
            b':' => output.write_all(b": ")?,
            c if is_space(&c) => {}
            _ => output.write_all(&[c])?,
        }
    }
    Ok(())
}

fn indent(output: &mut impl Write, depth: usize) -> io::Result<()> {
    const SPACES: [u8; 64] = [b' '; 64];
    output.write_all(b"\n")?;
    let mut remaining = depth * 2;
    while remaining > 0 {
        let chunk = remaining.min(SPACES.len());
        output.write_all(&SPACES[..chunk])?;
        remaining -= chunk;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn snapshot(columns: &[(&str, u32)], rows: &[&[Option<&str>]]) -> Snapshot {
        Snapshot {
            columns: columns
                .iter()
                .map(|&(name, oid)| Column {
                    name: name.into(),
                    oid,
                })
                .collect(),
            rows: rows
                .iter()
                .map(|row| row.iter().map(|value| value.map(str::to_owned)).collect())
                .collect(),
            tag: "SELECT".into(),
            affected: None,
            too_large: false,
        }
    }

    #[test]
    fn cell_json_pretty_prints_without_rewriting_values() {
        let raw = r#"{"z":[12345678901234567890.123,{"escaped":"a \"quoted\" value"}],"z":{}}"#;
        let expected = concat!(
            "{\n",
            "  \"z\": [\n",
            "    12345678901234567890.123,\n",
            "    {\n",
            "      \"escaped\": \"a \\\"quoted\\\" value\"\n",
            "    }\n",
            "  ],\n",
            "  \"z\": {}\n",
            "}"
        );
        assert_eq!(pretty_cell_json(raw).as_deref(), Some(expected));
        assert_eq!(pretty_cell_json("true").as_deref(), Some("true"));
        assert_eq!(pretty_cell_json("{"), None);
    }

    #[test]
    fn json_preserves_types_precision_names_and_order() -> Result<(), String> {
        let result = snapshot(
            &[
                ("n", 1700),
                ("n", 20),
                ("n_2", 16),
                ("n", 114),
                ("n_3", 25),
                ("n_2", 25),
                ("missing", 25),
                ("float", 701),
                ("nan", 700),
                ("array", 1007),
            ],
            &[&[
                Some("123456789012345678901234.000000000001"),
                Some("9223372036854775807"),
                Some("f"),
                Some(r#"{"z":[true,184467440737095516161],"a":null}"#),
                Some(r#"{"z":9}"#),
                Some(""),
                None,
                Some("-0"),
                Some("NaN"),
                Some("{1,2}"),
            ]],
        );
        assert_eq!(
            result.json()?,
            r#"[
  {
    "n": 123456789012345678901234.000000000001,
    "n_4": 9223372036854775807,
    "n_2": false,
    "n_5": {
      "z": [
        true,
        184467440737095516161
      ],
      "a": null
    },
    "n_3": "{\"z\":9}",
    "n_2_2": "",
    "missing": null,
    "float": -0,
    "nan": "NaN",
    "array": "{1,2}"
  }
]"#
        );
        Ok(())
    }

    #[test]
    fn json_embeds_jsonb_scalars_and_retains_float_spelling() -> Result<(), String> {
        let result = snapshot(
            &[
                ("number", 3802),
                ("string", 3802),
                ("true", 16),
                ("infinity", 1700),
                ("finite", 701),
            ],
            &[&[
                Some("42"),
                Some(r#""abc""#),
                Some("t"),
                Some("-Infinity"),
                Some("1.234e+100"),
            ]],
        );
        let json = result.json()?;
        assert!(json.contains(r#""number": 42"#));
        assert!(json.contains(r#""string": "abc""#));
        assert!(json.contains(r#""true": true"#));
        assert!(json.contains(r#""infinity": "-Infinity""#));
        assert!(json.contains(r#""finite": 1.234e+100"#));
        Ok(())
    }

    #[test]
    fn embedded_json_preserves_duplicate_keys_number_spellings_and_string_whitespace()
    -> Result<(), String> {
        let result = snapshot(
            &[("data", 114)],
            &[&[Some(r#" { "a" : -0, "a": [1E-5, { }, [ ], "a , \" b"] } "#)]],
        );
        assert_eq!(
            result.json()?,
            r#"[
  {
    "data": {
      "a": -0,
      "a": [
        1E-5,
        {},
        [],
        "a , \" b"
      ]
    }
  }
]"#
        );
        Ok(())
    }

    #[test]
    fn preview_limit_leaves_full_json_export_available() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("full.json");
        let result = snapshot(&[("a", 114)], &[&[Some(r#"[[{"a":"💡"}]]"#)]]);
        let error = result.json_with_budget(24).unwrap_err();
        assert!(error.contains("too large for JSON preview"));
        result.export(&path, Format::Json)?;
        assert_eq!(fs::read_to_string(path)?, result.json()?);
        Ok(())
    }

    #[test]
    fn exports_raw_csv_and_exact_json_view() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let csv = directory.path().join("test.csv");
        let json = directory.path().join("test.json");
        let result = snapshot(
            &[("same", 25), ("same", 25), ("num", 1700)],
            &[
                &[Some("α,\"β\"\nline"), None, Some("1.500")],
                &[Some(""), Some("last"), Some("0")],
            ],
        );
        result.export(&csv, Format::Csv)?;
        assert_eq!(
            fs::read_to_string(&csv)?,
            "same,same,num\n\"α,\"\"β\"\"\nline\",,1.500\n,last,0\n"
        );
        result.export(&json, Format::Json)?;
        assert_eq!(fs::read_to_string(&json)?, result.json()?);
        Ok(())
    }

    #[test]
    fn exports_headers_and_empty_json_for_zero_rows() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("results");
        let result = snapshot(&[("a", 16), ("second", 25)], &[]);
        result.export(&path, Format::Csv)?;
        assert_eq!(fs::read_to_string(&path)?, "a,second\n");
        result.export(&path, Format::Json)?;
        assert_eq!(fs::read_to_string(&path)?, "[]");
        Ok(())
    }

    #[test]
    fn failed_exports_preserve_destination_and_remove_temporary_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("results.json");
        fs::write(&path, b"existing")?;
        let bad_json = snapshot(
            &[("value", 114)],
            &[&[Some("null")], &[Some("fixture-private")]],
        );
        let error = bad_json.export(&path, Format::Json).unwrap_err();
        assert!(error.contains("row 2, column 1"));
        assert!(!error.contains("fixture-private"));
        assert_eq!(fs::read(&path)?, b"existing");
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        let invalid_shape = snapshot(&[("value", 25)], &[&[]]);
        assert!(invalid_shape.json().is_err());
        assert!(invalid_shape.export(&path, Format::Csv).is_err());
        assert_eq!(fs::read(&path)?, b"existing");
        let result = snapshot(&[("value", 25)], &[]);
        assert!(result.export(directory.path(), Format::Csv).is_err());
        Ok(())
    }
}
