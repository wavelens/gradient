/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::Value;

const MAX_TEXT_BYTES: usize = 16 * 1024;

/// Shorten each text in the file once. Do that before packages load, because many packages can share one text. Append the hash of the full text at the end, so different long IDs stay distinct.
pub(super) fn shorten_long_texts(document: &mut Value) {
    match document {
        Value::String(text) if text_exceeds_limit(text) => {
            *text = shorten_text_with_hash(text.trim(), MAX_TEXT_BYTES);
        }
        Value::Array(items) => items.iter_mut().for_each(shorten_long_texts),
        Value::Object(fields) => fields.values_mut().for_each(shorten_long_texts),
        _ => {}
    }
}

pub fn shorten_text_with_hash(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    let start = &text[..text.floor_char_boundary(max_bytes)];
    format!("{start}… {:016x}", hasher.finish())
}

pub(super) fn text_exceeds_limit(text: &str) -> bool {
    text.len() > MAX_TEXT_BYTES
}
