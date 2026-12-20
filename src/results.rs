use serde::ser::{Error as _, SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::io::{self, Write};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub oid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Option<String>>>,
    pub tag: String,
    pub affected: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Json,
}

impl Snapshot {
    pub fn json(&self) -> Result<String, String> {
        self.check_shape()?;
        serde_json::to_string_pretty(&JsonRows(self)).map_err(|error| error.to_string())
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
                serde_json::to_writer_pretty(&mut writer, &JsonRows(self))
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

    fn check_shape(&self) -> Result<(), String> {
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

struct JsonRows<'a>(&'a Snapshot);

impl Serialize for JsonRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let keys = json_keys(&self.0.columns);
        let mut sequence = serializer.serialize_seq(Some(self.0.rows.len()))?;
        for (index, row) in self.0.rows.iter().enumerate() {
            sequence.serialize_element(&JsonRow {
                keys: &keys,
                columns: &self.0.columns,
                row,
                index,
            })?;
        }
        sequence.end()
    }
}

struct JsonRow<'a> {
    keys: &'a [String],
    columns: &'a [Column],
    row: &'a [Option<String>],
    index: usize,
}

impl Serialize for JsonRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut object = serializer.serialize_map(Some(self.keys.len()))?;
        for (index, ((key, column), cell)) in
            self.keys.iter().zip(self.columns).zip(self.row).enumerate()
        {
            let value = json_cell(column.oid, cell.as_deref()).map_err(|kind| {
                S::Error::custom(format!(
                    "Invalid PostgreSQL {kind} in result row {}, column {}.",
                    self.index + 1,
                    index + 1
                ))
            })?;
            object.serialize_entry(key, &value)?;
        }
        object.end()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum JsonCell<'a> {
    Null,
    Boolean(bool),
    Number(&'a RawValue),
    Json(Box<RawValue>),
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
        114 | 3802 => pretty_embedded_json(text).map(JsonCell::Json),
        _ => Ok(JsonCell::Text(text)),
    }
}

fn pretty_embedded_json(text: &str) -> Result<Box<RawValue>, &'static str> {
    let raw = serde_json::from_str::<&RawValue>(text).map_err(|_| "JSON")?;
    let mut formatted = String::new();
    let mut chars = raw.get().chars().peekable();
    // The raw fragment starts at a field of an object inside the result array.
    let mut depth = 2;
    let mut quoted = false;
    let mut escaped = false;
    let is_space = |c: &char| matches!(c, ' ' | '\n' | '\r' | '\t');

    while let Some(c) = chars.next() {
        if quoted {
            formatted.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            }
            continue;
        }
        match c {
            '"' => {
                quoted = true;
                formatted.push(c);
            }
            '[' | '{' => {
                formatted.push(c);
                while chars.next_if(is_space).is_some() {}
                if let Some(close) = chars.next_if_eq(&if c == '[' { ']' } else { '}' }) {
                    formatted.push(close);
                } else {
                    depth += 1;
                    indent(&mut formatted, depth);
                }
            }
            ']' | '}' => {
                depth -= 1;
                indent(&mut formatted, depth);
                formatted.push(c);
            }
            ',' => {
                formatted.push(c);
                indent(&mut formatted, depth);
            }
            ':' => formatted.push_str(": "),
            c if is_space(&c) => {}
            _ => formatted.push(c),
        }
    }
    RawValue::from_string(formatted).map_err(|_| "JSON")
}

fn indent(output: &mut String, depth: usize) {
    output.push('\n');
    for _ in 0..depth {
        output.push_str("  ");
    }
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
        }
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
