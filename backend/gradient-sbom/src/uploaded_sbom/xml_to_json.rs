/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::mem;

use quick_xml::XmlVersion;
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesRef, BytesStart, Event};
use quick_xml::name::QName;
use quick_xml::reader::Reader;
use serde_json::{Map, Value, json};

use gradient_lockfile_reader::text_document_fields::line_at;

const NAMESPACE: &str = "http://cyclonedx.org/schema/bom/";
const MAX_DEPTH: usize = 128;
const MAX_MESSAGE_LENGTH: usize = 300;
const ENTITIES_NOT_ALLOWED: &str = "DOCTYPE and custom entities are not allowed";
const LISTS: [&str; 10] = [
    "assemblies",
    "authors",
    "components",
    "compositions",
    "dependencies",
    "externalReferences",
    "hashes",
    "licenses",
    "properties",
    "services",
];

struct OpenElement {
    name: String,
    fields: Map<String, Value>,
    items: Vec<Value>,
    text: String,
    has_children: bool,
}

struct XmlToJson {
    prefix: Option<String>,
    namespace: String,
    open: Vec<OpenElement>,
    ignored_depth: usize,
    nested_dependencies: Vec<Value>,
    document: Option<Value>,
}

pub(super) fn cyclonedx_xml_to_json(text: &str) -> Result<Value, String> {
    let mut reader = Reader::from_str(text);
    let mut converter: Option<XmlToJson> = None;
    loop {
        let start = reader.buffer_position();
        let event = reader.read_event();
        let error_start = reader.error_position();
        let at_line = |offset: u64, message: &str| {
            let offset = usize::try_from(offset).unwrap_or(text.len());
            let message: String = message.chars().take(MAX_MESSAGE_LENGTH).collect();
            format!("line {}: {message}", line_at(text.as_bytes(), offset))
        };
        let result = match event.map_err(|error| at_line(error_start, &error.to_string()))? {
            Event::Start(element) => match &mut converter {
                Some(converter) => converter.open_element(&element),
                None => XmlToJson::from_root(&element).map(|root| converter = Some(root)),
            },
            Event::Empty(element) => match &mut converter {
                Some(converter) => converter
                    .open_element(&element)
                    .map(|()| converter.close_element()),
                None => Err("the file lists no packages".to_owned()),
            },
            Event::End(_) => {
                converter.iter_mut().for_each(XmlToJson::close_element);
                Ok(())
            }
            Event::Text(part) => part
                .decode()
                .map(|part| converter.iter_mut().for_each(|open| open.add_text(&part)))
                .map_err(|error| error.to_string()),
            Event::CData(part) => part
                .decode()
                .map(|part| converter.iter_mut().for_each(|open| open.add_text(&part)))
                .map_err(|error| error.to_string()),
            Event::GeneralRef(reference) => character_of(&reference)
                .map(|part| converter.iter_mut().for_each(|open| open.add_text(&part))),
            Event::DocType(_) => Err(ENTITIES_NOT_ALLOWED.to_owned()),
            Event::Decl(_) | Event::PI(_) | Event::Comment(_) => Ok(()),
            Event::Eof => {
                return converter
                    .and_then(|converter| converter.document)
                    .ok_or_else(|| at_line(start, "the XML ends too early"));
            }
        };
        result.map_err(|message| at_line(start, &message))?;
    }
}

fn character_of(reference: &BytesRef<'_>) -> Result<String, String> {
    if let Some(character) = reference
        .resolve_char_ref()
        .map_err(|error| error.to_string())?
    {
        return Ok(character.to_string());
    }
    let name = reference.decode().map_err(|error| error.to_string())?;
    resolve_xml_entity(&name)
        .map(str::to_owned)
        .ok_or_else(|| ENTITIES_NOT_ALLOWED.to_owned())
}

impl XmlToJson {
    fn from_root(root: &BytesStart<'_>) -> Result<Self, String> {
        let (prefix, name) = prefix_and_name(root.name());
        let namespace_key = match &prefix {
            Some(prefix) => format!("xmlns:{prefix}"),
            None => "xmlns".to_owned(),
        };
        let namespace = attributes(root)
            .find_map(|attribute| match attribute {
                Ok((key, value)) => (key == namespace_key).then_some(Ok(value)),
                Err(error) => Some(Err(error)),
            })
            .transpose()?
            .unwrap_or_default();
        let version = namespace.strip_prefix(NAMESPACE);
        let (Some(version), "bom") = (version, &*name) else {
            return Err("the file is no SBOM".to_owned());
        };
        let fields = [("specVersion".to_owned(), version.into())];
        Ok(Self {
            prefix,
            open: vec![OpenElement::new(name, fields.into_iter().collect())],
            namespace,
            ignored_depth: 0,
            nested_dependencies: Vec::new(),
            document: None,
        })
    }

    fn open_element(&mut self, element: &BytesStart<'_>) -> Result<(), String> {
        if self.open.len() + self.ignored_depth >= MAX_DEPTH {
            return Err("the file has too many elements inside each other".to_owned());
        }
        if self.document.is_some() {
            return Err("the XML has more than one root element".to_owned());
        }
        let (prefix, name) = prefix_and_name(element.name());
        let mut is_ignored = self.ignored_depth > 0 || prefix != self.prefix;
        let mut fields = Map::new();
        for attribute in attributes(element) {
            let (key, value) = attribute?;
            if key == "xmlns" && prefix.is_none() {
                is_ignored |= value != self.namespace;
            } else if !key.contains(':') && key != "xmlns" {
                fields.insert(key, value.into());
            }
        }
        if is_ignored {
            self.ignored_depth += 1;
        } else {
            self.open.push(OpenElement::new(name, fields));
        }
        Ok(())
    }

    fn add_text(&mut self, text: &str) {
        if self.ignored_depth == 0
            && let Some(element) = self.open.last_mut()
            && !element.has_children
        {
            element.text.push_str(text);
        }
    }

    fn close_element(&mut self) {
        if self.ignored_depth > 0 {
            self.ignored_depth -= 1;
            return;
        }
        let Some(mut element) = self.open.pop() else {
            return;
        };
        let name = mem::take(&mut element.name);
        let Some(parent) = self.open.last_mut() else {
            let nested = mem::take(&mut self.nested_dependencies);
            if let Some(Value::Array(entries)) = element.fields.get_mut("dependencies") {
                entries.extend(nested);
            }
            self.document = Some(Value::Object(element.fields));
            return;
        };
        parent.has_children = true;
        parent.text.clear();
        if name == "dependency" && parent.name == "dependency" {
            let reference = element.fields.get("ref").cloned().unwrap_or(Value::Null);
            parent.add_field("dependsOn", json!([reference]));
            if element.fields.contains_key("dependsOn") {
                self.nested_dependencies.push(Value::Object(element.fields));
            }
            return;
        }
        let value = element.into_value(&name);
        if parent.is_list() {
            parent.items.push(match (&*parent.name, &*name, value) {
                ("licenses", "expression", Value::Object(mut fields)) => {
                    let expression = fields.remove("content").unwrap_or(Value::Null);
                    fields.insert(name, expression);
                    Value::Object(fields)
                }
                ("licenses", _, value) => json!({ name: value }),
                (_, "assembly", value) => value.get("ref").cloned().unwrap_or(value),
                (_, _, value) => value,
            });
        } else if parent.name == "composition"
            && name == "dependencies"
            && let Value::Array(entries) = value
        {
            let references = entries
                .into_iter()
                .map(|entry| entry.get("ref").cloned().unwrap_or(entry));
            parent.fields.insert(name, references.collect());
        } else {
            parent.add_field(&name, value);
        }
    }
}

impl OpenElement {
    fn new(name: String, fields: Map<String, Value>) -> Self {
        Self {
            name,
            fields,
            items: Vec::new(),
            text: String::new(),
            has_children: false,
        }
    }

    fn is_list(&self) -> bool {
        LISTS.contains(&&*self.name)
    }

    fn add_field(&mut self, name: &str, value: Value) {
        match (self.fields.get_mut(name), value) {
            (Some(Value::Array(known)), Value::Array(more)) => known.extend(more),
            (Some(Value::Array(known)), value) => known.push(value),
            (Some(known), value) => *known = Value::Array(vec![known.take(), value]),
            (None, value) => {
                self.fields.insert(name.to_owned(), value);
            }
        }
    }

    fn into_value(mut self, name: &str) -> Value {
        if LISTS.contains(&name) {
            return Value::Array(self.items);
        }
        let text = self.text.trim();
        let text = match text {
            "" => Value::Null,
            text => text.into(),
        };
        if self.fields.is_empty() {
            return text;
        }
        if !text.is_null() {
            let key = if name == "property" {
                "value"
            } else {
                "content"
            };
            self.fields.insert(key.to_owned(), text);
        }
        Value::Object(self.fields)
    }
}

fn prefix_and_name(name: QName<'_>) -> (Option<String>, String) {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let prefix = name.prefix().map(|prefix| text(prefix.as_ref()));
    (prefix, text(name.local_name().as_ref()))
}

fn attributes(element: &BytesStart<'_>) -> impl Iterator<Item = Result<(String, String), String>> {
    let mut attributes = element.attributes();
    attributes.with_checks(false);
    attributes.map(|attribute| {
        let attribute = attribute.map_err(|error| error.to_string())?;
        let value = attribute
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(|error| error.to_string())?;
        let key = String::from_utf8_lossy(attribute.key.as_ref()).into_owned();
        Ok((key, value.into_owned()))
    })
}
