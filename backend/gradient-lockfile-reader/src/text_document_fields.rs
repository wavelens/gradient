/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;

use serde::Deserializer;
use serde::de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

use crate::bracket_nesting_check::brackets_may_exceed_limit;

const MAX_MESSAGE_LENGTH: usize = 300;
const MAX_YAML_EVENTS: usize = 2_000_000;
const YAML_LINE_BREAK_CHARS: [char; 5] = ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'];

pub fn parse_json(text: &str) -> Result<Value, String> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    SizeLimitedValueSeed(&Cell::new(usize::MAX))
        .deserialize(&mut deserializer)
        .and_then(|value| deserializer.end().map(|()| value))
        .map_err(|error| error_at_line(error.line(), &error.to_string()))
}

pub fn parse_toml(text: &str) -> Result<Value, String> {
    toml::de::Deserializer::parse(text)
        .and_then(|deserializer| {
            SizeLimitedValueSeed(&Cell::new(usize::MAX)).deserialize(deserializer)
        })
        .map_err(|error| {
            let start = error.span().map_or(0, |span| span.start);
            error_at_line(line_at(text.as_bytes(), start), error.message())
        })
}

pub fn parse_yaml(text: &str) -> Result<Vec<Value>, String> {
    reject_yaml_directives(text)?;
    let is_event_start = |byte: &&u8| matches!(byte, b'\n' | b':' | b',' | b'[' | b'{' | b'-');
    if text.as_bytes().iter().filter(is_event_start).count() > MAX_YAML_EVENTS {
        return Err("the file has too many values".to_owned());
    }
    if brackets_may_exceed_limit(text) {
        return Err("the file has too many lists or tables inside each other".to_owned());
    }
    let remaining = Cell::new(text.len() * 2);
    yaml_serde::Deserializer::from_str(text)
        .map(|document| {
            SizeLimitedValueSeed(&remaining)
                .deserialize(document)
                .map_err(|error| {
                    let line = error.location().map_or(1, |location| location.line());
                    error_at_line(line, &error.to_string())
                })
        })
        .collect()
}

fn reject_yaml_directives(text: &str) -> Result<(), String> {
    let starts_line = |(offset, _): &(usize, &str)| {
        let before = text[..*offset].chars().next_back();
        before.is_none_or(|character| YAML_LINE_BREAK_CHARS.contains(&character))
    };
    match text.match_indices('%').find(starts_line) {
        Some((offset, _)) => Err(error_at_line(
            line_at(text.as_bytes(), offset),
            "remove lines that start with %",
        )),
        None => Ok(()),
    }
}

fn error_at_line(line: usize, message: &str) -> String {
    let message = message.split(" at line ").next().unwrap_or(message);
    let message: String = message.chars().take(MAX_MESSAGE_LENGTH).collect();
    format!("line {}: {message}", line.max(1))
}

pub fn line_at(text: &[u8], offset: usize) -> usize {
    let before = text.get(..offset).unwrap_or(text);
    before.iter().filter(|byte| **byte == b'\n').count() + 1
}

pub fn numbered_lines(text: &str) -> impl Iterator<Item = (u32, &str)> {
    (1..).zip(text.lines())
}

pub fn lines_of_keys(text: &str, keys: &[&str]) -> Vec<u32> {
    if keys.is_empty() {
        return Vec::new();
    }
    let mut lines: HashMap<&str, u32> = keys.iter().map(|key| (*key, 1)).collect();
    let mut missing: HashMap<&str, ()> = keys.iter().map(|key| (*key, ())).collect();
    for (number, line) in numbered_lines(text) {
        let line = line.trim().trim_start_matches("? ");
        let key = match line.chars().next() {
            Some(quote @ ('"' | '\'')) => line[1..].split(quote).next(),
            _ => line.strip_suffix(':').or_else(|| line.split(": ").next()),
        };
        if let Some(key) = key
            && missing.remove(key).is_some()
        {
            lines.insert(key, number);
        }
    }
    lines.into_values().collect()
}

pub fn lines_of_tables(text: &str, header: &str, positions: &[usize]) -> Vec<u32> {
    if positions.is_empty() {
        return Vec::new();
    }
    let lines: Vec<u32> = numbered_lines(text)
        .filter(|(_, line)| line.trim() == header)
        .map(|(number, _)| number)
        .collect();
    let line_of = |position: &usize| lines.get(*position).copied().unwrap_or(1);
    positions.iter().map(line_of).collect()
}

pub fn text_field<'v>(value: &'v Value, key: &str) -> Option<&'v str> {
    value.get(key)?.as_str().filter(|text| !text.is_empty())
}

pub fn table_field<'v>(value: &'v Value, key: &str) -> impl Iterator<Item = (&'v str, &'v Value)> {
    let table = value.get(key).and_then(Value::as_object);
    table
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.as_str(), value))
}

pub fn list_field<'v>(value: &'v Value, key: &str) -> &'v [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

pub fn require_package_list(
    document: &Value,
    field: &str,
    has_expected_type: fn(&Value) -> bool,
    fields_allowed_without_packages: &[&str],
) -> Result<(), String> {
    let is_complete = match (document.get(field), document.as_object()) {
        (Some(packages), _) => has_expected_type(packages),
        (None, Some(table)) if !fields_allowed_without_packages.is_empty() => table
            .keys()
            .all(|key| fields_allowed_without_packages.contains(&key.as_str())),
        _ => false,
    };
    is_complete
        .then_some(())
        .ok_or_else(|| format!("the file has no field `{field}` with a list of packages"))
}

pub fn is_true(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn unsupported_version(version: Option<&Value>) -> String {
    let version = match version {
        None => "missing".to_owned(),
        Some(Value::String(version)) => version.chars().take(20).collect(),
        Some(version) => version.to_string().chars().take(20).collect(),
    };
    format!("unsupported version of the lock file format: {version}")
}

#[derive(Clone, Copy)]
struct SizeLimitedValueSeed<'a>(&'a Cell<usize>);

impl SizeLimitedValueSeed<'_> {
    fn use_bytes<E: Error>(self, bytes: usize) -> Result<(), E> {
        let remaining = self.0.get().checked_sub(bytes);
        self.0
            .set(remaining.ok_or_else(|| {
                E::custom("repeated parts make the content larger than the file")
            })?);
        Ok(())
    }

    fn value<E: Error>(self, value: impl Into<Value>) -> Result<Value, E> {
        self.use_bytes(1)?;
        Ok(value.into())
    }
}

impl<'de> DeserializeSeed<'de> for SizeLimitedValueSeed<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for SizeLimitedValueSeed<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a text, number, list or table")
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<Value, E> {
        self.value(value)
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<Value, E> {
        self.value(value)
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<Value, E> {
        self.value(value)
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<Value, E> {
        self.value(value)
    }

    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        self.value(())
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Value, E> {
        self.use_bytes(value.len())?;
        self.value(value)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        self.use_bytes(1)?;
        let mut list = Vec::new();
        while let Some(item) = items.next_element_seed(self)? {
            list.push(item);
        }
        Ok(Value::Array(list))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Value, A::Error> {
        self.use_bytes(1)?;
        let mut table = Map::new();
        while let Some(key) = entries.next_key::<String>()? {
            self.use_bytes(key.len())?;
            if table.insert(key, entries.next_value_seed(self)?).is_some() {
                return Err(A::Error::custom("a table has the same key twice"));
            }
        }
        Ok(Value::Object(table))
    }
}
