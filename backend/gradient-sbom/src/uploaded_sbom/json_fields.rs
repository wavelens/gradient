/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde_json::Value;

pub(super) fn text<'v>(value: &'v Value, key: &str) -> Result<Option<&'v str>, String> {
    as_text(value.get(key), key)
}

pub(super) fn as_text<'v>(value: Option<&'v Value>, key: &str) -> Result<Option<&'v str>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim()).filter(|text| !text.is_empty())),
        Some(_) => Err(format!("the field \"{key}\" is no text")),
    }
}

pub(super) fn list<'v>(value: &'v Value, key: &str) -> Result<&'v [Value], String> {
    as_list(value.get(key), key)
}

pub(super) fn as_list<'v>(value: Option<&'v Value>, key: &str) -> Result<&'v [Value], String> {
    match value {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err(format!("the field \"{key}\" is no list")),
    }
}

pub(super) fn texts<'v>(
    value: Option<&'v Value>,
    key: &str,
) -> Result<impl Iterator<Item = Result<&'v str, String>>, String> {
    let key = key.to_owned();
    let items = as_list(value, &key)?;
    Ok(items.iter().map(move |item| {
        as_text(Some(item), &key)?.ok_or_else(|| format!("the field \"{key}\" is no text"))
    }))
}

pub(super) fn object<'v>(value: &'v Value, key: &str) -> Result<Option<&'v Value>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(object @ Value::Object(_)) => Ok(Some(object)),
        Some(_) => Err(format!("the field \"{key}\" is no object")),
    }
}

pub(super) fn one_or_many(value: Option<&Value>) -> &[Value] {
    match value {
        None | Some(Value::Null) => &[],
        Some(Value::Array(items)) => items,
        Some(item) => std::slice::from_ref(item),
    }
}
