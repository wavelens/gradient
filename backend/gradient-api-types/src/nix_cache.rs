/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Text format of Nix binary caches for serde, as in `narinfo` and `nix-cache-info`: one
//! `Key: value` line per struct field. A list has one line per item, or one line for all items with
//! `space_separated_list`. `None` and empty optional values have no line.

use std::collections::{BTreeMap, btree_map};

use serde::de::value::{BorrowedStrDeserializer, SeqDeserializer};
use serde::de::{DeserializeSeed, IntoDeserializer, MapAccess, Visitor};
use serde::ser::{Impossible, SerializeSeq, SerializeStruct};
use serde::{Deserialize, Deserializer, Serialize, Serializer, forward_to_deserialize_any};
use thiserror::Error;

const ONE_LINE_SPACE_ITEMS_NAME: &str = "ONE_LINE_SPACE_ITEMS_NAME";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum UnwritableFieldValue {
    #[error("Control character in field {field}")]
    ControlCharacter { field: &'static str },
    #[error("Empty item or whitespace in an item of the space-separated field {field}")]
    BlankListItem { field: &'static str },
    #[error("The text format of the Nix cache can't store this type: {0}")]
    CannotWriteType(String),
}

impl serde::ser::Error for UnwritableFieldValue {
    fn custom<T: std::fmt::Display>(message: T) -> Self {
        Self::CannotWriteType(message.to_string())
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LineParseError {
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    #[error("line {line_number}: invalid value for {field}")]
    InvalidValue { line_number: usize, field: String },
    #[error("invalid value")]
    UnlocatedInvalidValue,
    #[error("line {line_number}: {line_format_error}")]
    InvalidLine {
        line_number: usize,
        line_format_error: LineFormatError,
    },
}

impl serde::de::Error for LineParseError {
    fn custom<T: std::fmt::Display>(_message_with_refused_value: T) -> Self {
        Self::UnlocatedInvalidValue
    }

    fn missing_field(field: &'static str) -> Self {
        Self::MissingField(field)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LineFormatError {
    #[error("empty line")]
    EmptyLine,
    #[error("control character")]
    ControlCharacter,
    #[error("not in the form ``Key: value``")]
    MissingColonSpaceBetweenKeyAndValue,
    #[error("key is not only ASCII letters and digits")]
    EmptyOrNonAlphanumericKey,
    #[error("whitespace around the value of {0}")]
    ValueHasLeadingOrTrailingWhitespace(String),
    #[error("duplicate key {0}")]
    DuplicateKey(String),
}

pub fn to_string<T: Serialize + ?Sized>(value: &T) -> Result<String, UnwritableFieldValue> {
    value.serialize(TextSerializer::default())
}

pub fn from_str<'de, T: Deserialize<'de>>(text: &'de str) -> Result<T, LineParseError> {
    let entries = text
        .strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .enumerate()
        .map(|(index, line)| {
            let line_number = index + 1;
            parse_key_value_line(line)
                .map(|(key, value)| (line_number, key, value))
                .map_err(|line_format_error| LineParseError::InvalidLine {
                    line_number,
                    line_format_error,
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    T::deserialize(KeyedLinesDeserializer::from_entries_by_key(entries))
}

/// Nix can read `nix-cache-info` this way. The parser can skip lines without a colon and ignore
/// whitespace around keys and values. Use `from_str` for signed narinfo files.
pub fn from_str_lenient<'de, T: Deserialize<'de>>(text: &'de str) -> Result<T, LineParseError> {
    let entries = text.lines().enumerate().filter_map(|(index, line)| {
        let (key, value) = line.split_once(':')?;
        Some((index + 1, key.trim(), value.trim()))
    });
    T::deserialize(KeyedLinesDeserializer::from_entries_by_key(entries))
}

pub fn deserialize_deriver<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.filter(|deriver| deriver != "unknown-deriver"))
}

pub mod space_separated_list {
    use std::marker::PhantomData;

    use super::{
        Deserialize, Deserializer, ONE_LINE_SPACE_ITEMS_NAME, Serialize, Serializer, Visitor,
    };

    pub fn serialize<T: Serialize, S: Serializer>(
        items: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_newtype_struct(ONE_LINE_SPACE_ITEMS_NAME, items)
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        deserializer
            .deserialize_newtype_struct(ONE_LINE_SPACE_ITEMS_NAME, NewtypeListVisitor(PhantomData))
    }

    struct NewtypeListVisitor<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for NewtypeListVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a list")
        }

        fn visit_newtype_struct<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            T::deserialize(deserializer)
        }
    }
}

macro_rules! refuse_types {
    ($($method:ident($($argument:ty),*) -> $ok:ty = $type_name:literal;)*) => {
        $(fn $method(self, $(_: $argument),*) -> Result<$ok, Self::Error> {
            Err(UnwritableFieldValue::CannotWriteType($type_name.to_owned()))
        })*
    };
}

macro_rules! refuse_types_without_text_form {
    () => {
        type Error = UnwritableFieldValue;
        type SerializeTuple = Impossible<Self::Ok, Self::Error>;
        type SerializeTupleStruct = Impossible<Self::Ok, Self::Error>;
        type SerializeTupleVariant = Impossible<Self::Ok, Self::Error>;
        type SerializeMap = Impossible<Self::Ok, Self::Error>;
        type SerializeStructVariant = Impossible<Self::Ok, Self::Error>;

        refuse_types! {
            serialize_f32(f32) -> Self::Ok = "f32";
            serialize_f64(f64) -> Self::Ok = "f64";
            serialize_char(char) -> Self::Ok = "char";
            serialize_bytes(&[u8]) -> Self::Ok = "bytes";
            serialize_unit() -> Self::Ok = "unit";
            serialize_unit_struct(&'static str) -> Self::Ok = "unit struct";
            serialize_unit_variant(&'static str, u32, &'static str) -> Self::Ok = "enum";
            serialize_tuple(usize) -> Self::SerializeTuple = "tuple";
            serialize_tuple_struct(&'static str, usize) -> Self::SerializeTupleStruct = "tuple struct";
            serialize_tuple_variant(&'static str, u32, &'static str, usize) -> Self::SerializeTupleVariant = "tuple variant";
            serialize_map(Option<usize>) -> Self::SerializeMap = "map";
            serialize_struct_variant(&'static str, u32, &'static str, usize) -> Self::SerializeStructVariant = "struct variant";
        }

        fn serialize_newtype_variant<T: Serialize + ?Sized>(
            self,
            _name: &'static str,
            _index: u32,
            _variant: &'static str,
            _value: &T,
        ) -> Result<Self::Ok, Self::Error> {
            Err(UnwritableFieldValue::CannotWriteType("newtype variant".to_owned()))
        }
    };
}

#[derive(Default)]
struct TextSerializer {
    text: String,
}

impl Serializer for TextSerializer {
    type Ok = String;
    type SerializeSeq = Impossible<String, UnwritableFieldValue>;
    type SerializeStruct = Self;

    refuse_types_without_text_form!();

    refuse_types! {
        serialize_bool(bool) -> String = "bool outside a struct";
        serialize_i8(i8) -> String = "number outside a struct";
        serialize_i16(i16) -> String = "number outside a struct";
        serialize_i32(i32) -> String = "number outside a struct";
        serialize_i64(i64) -> String = "number outside a struct";
        serialize_u8(u8) -> String = "number outside a struct";
        serialize_u16(u16) -> String = "number outside a struct";
        serialize_u32(u32) -> String = "number outside a struct";
        serialize_u64(u64) -> String = "number outside a struct";
        serialize_str(&str) -> String = "text outside a struct";
        serialize_none() -> String = "option outside a struct";
        serialize_seq(Option<usize>) -> Self::SerializeSeq = "list outside a struct";
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<String, Self::Error> {
        value.serialize(self)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<String, Self::Error> {
        value.serialize(self)
    }

    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Self, Self::Error> {
        Ok(self)
    }
}

impl SerializeStruct for TextSerializer {
    type Ok = String;
    type Error = UnwritableFieldValue;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        field: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        let mut values = Vec::new();
        value.serialize(FieldLineSerializer {
            field,
            values: &mut values,
        })?;
        for value in values {
            if value.chars().any(char::is_control) {
                return Err(UnwritableFieldValue::ControlCharacter { field });
            }
            for part in [field, ": ", &value, "\n"] {
                self.text.push_str(part);
            }
        }
        Ok(())
    }

    fn end(self) -> Result<String, Self::Error> {
        Ok(self.text)
    }
}

struct FieldLineSerializer<'values> {
    field: &'static str,
    values: &'values mut Vec<String>,
}

macro_rules! write_as_decimal {
    ($($method:ident: $type:ty),*) => {
        $(fn $method(self, number: $type) -> Result<(), Self::Error> {
            self.serialize_str(&number.to_string())
        })*
    };
}

impl Serializer for FieldLineSerializer<'_> {
    type Ok = ();
    type SerializeSeq = Self;
    type SerializeStruct = Impossible<(), UnwritableFieldValue>;

    refuse_types_without_text_form!();

    refuse_types! {
        serialize_struct(&'static str, usize) -> Self::SerializeStruct = "struct in a field";
    }

    write_as_decimal! {
        serialize_i8: i8, serialize_i16: i16, serialize_i32: i32, serialize_i64: i64,
        serialize_u8: u8, serialize_u16: u16, serialize_u32: u32, serialize_u64: u64
    }

    fn serialize_bool(self, value: bool) -> Result<(), Self::Error> {
        self.serialize_str(if value { "1" } else { "0" })
    }

    fn serialize_str(self, value: &str) -> Result<(), Self::Error> {
        self.values.push(value.to_owned());
        Ok(())
    }

    fn serialize_none(self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), Self::Error> {
        let mut values = Vec::new();
        value.serialize(FieldLineSerializer {
            field: self.field,
            values: &mut values,
        })?;
        self.values
            .extend(values.into_iter().filter(|value| !value.is_empty()));
        Ok(())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        if name != ONE_LINE_SPACE_ITEMS_NAME {
            return value.serialize(self);
        }
        let field = self.field;
        let mut items = Vec::new();
        value.serialize(FieldLineSerializer {
            field,
            values: &mut items,
        })?;
        for item in &items {
            if item.chars().any(char::is_control) {
                return Err(UnwritableFieldValue::ControlCharacter { field });
            }
            if item.is_empty() || item.contains(char::is_whitespace) {
                return Err(UnwritableFieldValue::BlankListItem { field });
            }
        }
        if !items.is_empty() {
            self.values.push(items.join(" "));
        }
        Ok(())
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self, Self::Error> {
        Ok(self)
    }
}

impl SerializeSeq for FieldLineSerializer<'_> {
    type Ok = ();
    type Error = UnwritableFieldValue;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, item: &T) -> Result<(), Self::Error> {
        item.serialize(FieldLineSerializer {
            field: self.field,
            values: self.values,
        })
    }

    fn end(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn parse_key_value_line(line: &str) -> Result<(&str, &str), LineFormatError> {
    if line.is_empty() {
        return Err(LineFormatError::EmptyLine);
    }
    if line.chars().any(char::is_control) {
        return Err(LineFormatError::ControlCharacter);
    }
    let (key, value) = line
        .split_once(": ")
        .or_else(|| Some((line.strip_suffix(':')?, "")))
        .ok_or(LineFormatError::MissingColonSpaceBetweenKeyAndValue)?;
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(LineFormatError::EmptyOrNonAlphanumericKey);
    }
    if value.trim() != value {
        return Err(LineFormatError::ValueHasLeadingOrTrailingWhitespace(
            key.to_owned(),
        ));
    }
    Ok((key, value))
}

struct KeyedLinesDeserializer<'de> {
    fields: btree_map::IntoIter<&'de str, Vec<(usize, &'de str)>>,
    next_field: Option<KeyValuesDeserializer<'de>>,
}

impl<'de> KeyedLinesDeserializer<'de> {
    fn from_entries_by_key(entries: impl IntoIterator<Item = (usize, &'de str, &'de str)>) -> Self {
        let mut fields = BTreeMap::<_, Vec<_>>::new();
        for (line_number, key, value) in entries {
            fields.entry(key).or_default().push((line_number, value));
        }
        Self {
            fields: fields.into_iter(),
            next_field: None,
        }
    }
}

impl<'de> Deserializer<'de> for KeyedLinesDeserializer<'de> {
    type Error = LineParseError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_map(self)
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option
        unit unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier
        ignored_any
    }
}

impl<'de> MapAccess<'de> for KeyedLinesDeserializer<'de> {
    type Error = LineParseError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        self.next_field = self
            .fields
            .next()
            .map(|(key, values)| KeyValuesDeserializer { key, values });
        self.next_field
            .as_ref()
            .map(|field| seed.deserialize(BorrowedStrDeserializer::new(field.key)))
            .transpose()
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let field = self
            .next_field
            .take()
            .ok_or(LineParseError::UnlocatedInvalidValue)?;
        let key = field.key;
        let first_line = field.values.first().map(|(line_number, _)| *line_number);
        seed.deserialize(field)
            .map_err(|error| match (error, first_line) {
                (LineParseError::UnlocatedInvalidValue, Some(line_number)) => {
                    LineParseError::InvalidValue {
                        line_number,
                        field: key.to_owned(),
                    }
                }
                (error, _) => error,
            })
    }
}

struct KeyValuesDeserializer<'de> {
    key: &'de str,
    values: Vec<(usize, &'de str)>,
}

impl<'de> KeyValuesDeserializer<'de> {
    fn single_value_with_line(&self) -> Result<(usize, &'de str), LineParseError> {
        match self.values.as_slice() {
            [single] => Ok(*single),
            [_, (line_number, _), ..] => Err(LineParseError::InvalidLine {
                line_number: *line_number,
                line_format_error: LineFormatError::DuplicateKey(self.key.to_owned()),
            }),
            [] => Err(LineParseError::UnlocatedInvalidValue),
        }
    }
}

impl<'de> IntoDeserializer<'de, LineParseError> for KeyValuesDeserializer<'de> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

macro_rules! read_as_decimal {
    ($($method:ident => $visit:ident: $type:ty),*) => {
        $(fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            let (_, value) = self.single_value_with_line()?;
            let number = value
                .parse::<$type>()
                .map_err(|_| LineParseError::UnlocatedInvalidValue)?;
            visitor.$visit(number)
        })*
    };
}

impl<'de> Deserializer<'de> for KeyValuesDeserializer<'de> {
    type Error = LineParseError;

    read_as_decimal! {
        deserialize_i8 => visit_i8: i8, deserialize_i16 => visit_i16: i16,
        deserialize_i32 => visit_i32: i32, deserialize_i64 => visit_i64: i64,
        deserialize_u8 => visit_u8: u8, deserialize_u16 => visit_u16: u16,
        deserialize_u32 => visit_u32: u32, deserialize_u64 => visit_u64: u64
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_borrowed_str(self.single_value_with_line()?.1)
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_bool(self.single_value_with_line()?.1 == "1")
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.values.as_slice() {
            [(_, "")] => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        if name != ONE_LINE_SPACE_ITEMS_NAME {
            return visitor.visit_newtype_struct(self);
        }
        let (line_number, value) = self.single_value_with_line()?;
        let items = value.split_whitespace().map(|item| Self {
            key: self.key,
            values: vec![(line_number, item)],
        });
        visitor.visit_newtype_struct(SeqDeserializer::new(items))
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let key = self.key;
        let items = self.values.into_iter().map(|value| Self {
            key,
            values: vec![value],
        });
        visitor.visit_seq(SeqDeserializer::new(items))
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_unit()
    }

    forward_to_deserialize_any! {
        i128 u128 f32 f64 char str string bytes byte_buf unit unit_struct tuple tuple_struct map
        struct enum identifier
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Document {
        name: String,
        enabled: bool,
        priority: i32,
        size: Option<u64>,
        note: Option<String>,
        #[serde(default)]
        line: Vec<String>,
        #[serde(default, with = "space_separated_list")]
        words: Vec<String>,
    }

    fn document() -> Document {
        Document {
            name: "a name".into(),
            enabled: true,
            priority: -4,
            size: Some(5_000_000_000),
            note: None,
            line: vec!["first".into(), "second: 2".into()],
            words: vec!["a".into(), "b".into()],
        }
    }

    const DOCUMENT_TEXT: &str = "Name: a name\nEnabled: 1\nPriority: -4\nSize: 5000000000\n\
Line: first\nLine: second: 2\nWords: a b\n";

    #[test]
    fn struct_is_written_as_lines_and_read_back() {
        assert_eq!(to_string(&document()).unwrap(), DOCUMENT_TEXT);
        assert_eq!(from_str::<Document>(DOCUMENT_TEXT).unwrap(), document());
    }

    #[test]
    fn json_keeps_the_space_separated_list_as_array() {
        let json = serde_json::to_value(document()).unwrap();
        assert_eq!(json["Words"], serde_json::json!(["a", "b"]));
        assert_eq!(json["Enabled"], true);
        assert_eq!(
            serde_json::from_value::<Document>(json).unwrap(),
            document()
        );
    }

    #[test]
    fn empty_lists_and_empty_optional_values_have_no_line() {
        let empty = Document {
            note: Some(String::new()),
            ..Document::default()
        };
        assert_eq!(
            to_string(&empty).unwrap(),
            "Name: \nEnabled: 0\nPriority: 0\n"
        );
        let read: Document =
            from_str("Name:\nEnabled: 0\nPriority: 0\nSize:\nNote: \nWords: \n").unwrap();
        assert_eq!(read, Document::default());
    }

    #[test]
    fn values_that_would_change_the_lines_are_not_written() {
        for line_break in ["x\nEnabled: 1", "x\r"] {
            assert_eq!(
                to_string(&Document {
                    name: line_break.into(),
                    ..document()
                }),
                Err(UnwritableFieldValue::ControlCharacter { field: "Name" })
            );
        }
        for word in ["", "a b"] {
            assert_eq!(
                to_string(&Document {
                    words: vec![word.into()],
                    ..document()
                }),
                Err(UnwritableFieldValue::BlankListItem { field: "Words" })
            );
        }
    }

    #[test]
    fn only_structs_with_flat_fields_are_written() {
        assert!(matches!(
            to_string(&vec!["a"]),
            Err(UnwritableFieldValue::CannotWriteType(_))
        ));
        assert!(matches!(
            to_string(&std::collections::HashMap::from([("a", 1)])),
            Err(UnwritableFieldValue::CannotWriteType(_))
        ));
    }

    #[test]
    fn parse_errors_have_line_and_field_without_the_refused_value() {
        for (text, message) in [
            ("Enabled: 1\n", "missing required field: Name"),
            (
                "Name: a\nEnabled: 1\nPriority: secret\n",
                "line 3: invalid value for Priority",
            ),
            ("Name: a\nName: secret\n", "line 2: duplicate key Name"),
        ] {
            let error = from_str::<Document>(text).unwrap_err();
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn unknown_keys_are_ignored_even_when_repeated() {
        let text = format!("{DOCUMENT_TEXT}Other: a\nOther: b\n");
        assert_eq!(from_str::<Document>(&text).unwrap(), document());
    }

    #[test]
    fn lenient_parse_skips_lines_without_colon_and_trims() {
        let text = "\r\n<garbage>\nName:a\r\n Enabled : 1 \nPriority: 40\n\n";
        assert!(from_str::<Document>(text).is_err());
        let read: Document = from_str_lenient(text).unwrap();
        assert_eq!(
            read,
            Document {
                name: "a".into(),
                enabled: true,
                priority: 40,
                ..Document::default()
            }
        );
    }

    #[test]
    fn unknown_deriver_is_read_as_none() {
        #[derive(Deserialize)]
        struct Deriver {
            #[serde(default, deserialize_with = "deserialize_deriver")]
            deriver: Option<String>,
        }
        for (text, deriver) in [
            ("deriver: unknown-deriver", None),
            ("deriver:", None),
            ("other: x", None),
            ("deriver: a.drv", Some("a.drv")),
        ] {
            assert_eq!(
                from_str::<Deriver>(text).unwrap().deriver.as_deref(),
                deriver
            );
        }
    }
}
