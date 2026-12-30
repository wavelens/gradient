/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;
use std::sync::{LazyLock, Mutex, PoisonError};

use serde_json::{Map, Value};
use spdx::detection::{LicenseType, Store, TextData};
use spdx::expression::{ExprNode, Operator};
use spdx::{Expression, LicenseItem, LicenseReq, ParseMode};

const MAX_EXPRESSION_BYTES: usize = 16 * 1024;
const MAX_PARENTHESIS_DEPTH: usize = 64;
const MIN_LICENSE_CONFIDENCE: f32 = 0.9;
/// Bump this number for every change to license detection or every update of the `spdx` crate. The database can then re-detect the license for every text.
pub const DETECTOR_REVISION: i32 = 1;
const PARSE_MODE: ParseMode = ParseMode {
    allow_deprecated: true,
    allow_postfix_plus_on_gpl: true,
    ..ParseMode::STRICT
};

const REPLACED_SPDX_LICENSES: [(&str, &str, Option<&str>); 13] = [
    ("BSD-2-Clause-NetBSD", "BSD-2-Clause", None),
    (
        "GPL-2.0-with-GCC-exception",
        "GPL-2.0-only",
        Some("GCC-exception-2.0"),
    ),
    (
        "GPL-2.0-with-autoconf-exception",
        "GPL-2.0-only",
        Some("Autoconf-exception-2.0"),
    ),
    (
        "GPL-2.0-with-bison-exception",
        "GPL-2.0-only",
        Some("Bison-exception-2.2"),
    ),
    (
        "GPL-2.0-with-classpath-exception",
        "GPL-2.0-only",
        Some("Classpath-exception-2.0"),
    ),
    (
        "GPL-2.0-with-font-exception",
        "GPL-2.0-only",
        Some("Font-exception-2.0"),
    ),
    (
        "GPL-3.0-with-GCC-exception",
        "GPL-3.0-only",
        Some("GCC-exception-3.1"),
    ),
    (
        "GPL-3.0-with-autoconf-exception",
        "GPL-3.0-only",
        Some("Autoconf-exception-3.0"),
    ),
    ("Nunit", "zlib-acknowledgement", None),
    ("StandardML-NJ", "SMLNJ", None),
    ("bzip2-1.0.5", "bzip2-1.0.6", None),
    ("eCos-2.0", "GPL-2.0-or-later", Some("eCos-exception-2.0")),
    (
        "wxWindows",
        "GPL-2.0-or-later",
        Some("WxWindows-exception-3.1"),
    ),
];

const NON_SPDX_LICENSE_NAMES_TO_SPDX_IDS: [(&str, &str); 40] = [
    ("0bsd", "0BSD"),
    ("2 clause bsd", "BSD-2-Clause"),
    ("3 clause bsd", "BSD-3-Clause"),
    ("agplv3+", "AGPL-3.0-or-later"),
    ("apache 2", "Apache-2.0"),
    ("apache 2.0", "Apache-2.0"),
    ("apache software 2.0", "Apache-2.0"),
    ("apache software version 2.0", "Apache-2.0"),
    ("apache v2", "Apache-2.0"),
    ("apache v2.0", "Apache-2.0"),
    ("apache version 2.0", "Apache-2.0"),
    ("apache2", "Apache-2.0"),
    ("apache2.0", "Apache-2.0"),
    ("artistic 2.0", "Artistic-2.0"),
    ("asl 2.0", "Apache-2.0"),
    ("boost software 1.0", "BSL-1.0"),
    ("bsd 2 clause", "BSD-2-Clause"),
    ("bsd 3 clause", "BSD-3-Clause"),
    ("bsd2", "BSD-2-Clause"),
    ("bsd3", "BSD-3-Clause"),
    ("eclipse public 1.0", "EPL-1.0"),
    ("eclipse public 2.0", "EPL-2.0"),
    ("expat", "MIT"),
    ("gplv2+", "GPL-2.0-or-later"),
    ("gplv3+", "GPL-3.0-or-later"),
    ("isc", "ISC"),
    ("lgplv2.1+", "LGPL-2.1-or-later"),
    ("lgplv3+", "LGPL-3.0-or-later"),
    ("mit", "MIT"),
    ("modified bsd", "BSD-3-Clause"),
    ("mozilla public 2.0", "MPL-2.0"),
    ("mozilla public version 2.0", "MPL-2.0"),
    ("mpl 2.0", "MPL-2.0"),
    ("mpl2", "MPL-2.0"),
    ("mplv2.0", "MPL-2.0"),
    ("new bsd", "BSD-3-Clause"),
    ("revised bsd", "BSD-3-Clause"),
    ("simplified bsd", "BSD-2-Clause"),
    ("unlicense", "Unlicense"),
    ("zlib", "Zlib"),
];

const REPLACED_SPDX_EXCEPTION: (&str, &str) = ("Nokia-Qt-exception-1.1", "Qt-LGPL-exception-1.1");

static SCANCODE_LICENSE_NAME_BY_ID: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("scancode-licenses.json"))
        .expect("The embedded list of ScanCode licenses is valid JSON.")
});

static KNOWN_LICENSE_TEXTS: LazyLock<Store> =
    LazyLock::new(|| Store::load_inline().expect("embedded license texts are readable"));

/// Expressions that come from `from_str`, `from_nix_meta` or `combine_expressions_with_operator` have sorted parts without duplicates in `And` and `Or`. So equal licenses give equal text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LicenseExpression {
    Spdx(String),
    Reference(String),
    And(Vec<Self>),
    Or(Vec<Self>),
    With { license: String, exception: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NixMetaLicense {
    Expression(LicenseExpression),
    LicenseList(LicenseExpression),
    NameOnly(String),
    SuggestedFromPackage { license: String, pname: String },
    Missing,
}

impl LicenseExpression {
    pub fn from_nix_meta(value: &Value) -> NixMetaLicense {
        if let Some(expression) = Self::from_nix_meta_value(value) {
            let is_single = |license| {
                Self::from_nix_meta_value(license)
                    .is_some_and(|license| license.is_single_license())
            };
            let is_list = matches!(expression, Self::And(_))
                && value
                    .as_array()
                    .is_some_and(|list| list.iter().all(is_single));
            return if is_list {
                NixMetaLicense::LicenseList(expression)
            } else {
                NixMetaLicense::Expression(expression)
            };
        }

        let names = collect_license_names(value);
        if names.is_empty() {
            NixMetaLicense::Missing
        } else {
            NixMetaLicense::NameOnly(names.join(", "))
        }
    }

    fn from_nix_meta_value(value: &Value) -> Option<Self> {
        let fields = match value {
            Value::String(text) => return text.parse().ok(),
            Value::Array(licenses) => return Self::from_nix_meta_list(licenses, Operator::And),
            Value::Object(fields) => fields,
            _ => return None,
        };
        let text = |name: &str| fields.get(name).and_then(Value::as_str);
        let single_license = || match Self::from_nix_meta_value(fields.get("license")?)? {
            Self::Spdx(id) | Self::Reference(id) => Some(id),
            _ => None,
        };

        match text("licenseType") {
            Some("compound") => {
                let operator = match text("operator")? {
                    "AND" => Operator::And,
                    "OR" => Operator::Or,
                    _ => return None,
                };
                Self::from_nix_meta_list(fields.get("licenses")?.as_array()?, operator)
            }
            Some("exception") => {
                let exception = fields.get("exception")?.get("spdxId")?.as_str()?;
                format!("{} WITH {exception}", single_license()?)
                    .parse()
                    .ok()
            }
            Some("plus") => format!("{}+", single_license()?).parse().ok(),
            _ => text("spdxId")?.parse().ok(),
        }
    }

    fn from_nix_meta_list(licenses: &[Value], operator: Operator) -> Option<Self> {
        let parts = licenses
            .iter()
            .map(Self::from_nix_meta_value)
            .collect::<Option<Vec<_>>>()?;
        Self::combine_expressions_with_operator(parts, operator)
    }

    pub fn combine_expressions_with_operator(
        parts: impl IntoIterator<Item = Self>,
        operator: Operator,
    ) -> Option<Self> {
        let mut parts: Vec<Self> = parts
            .into_iter()
            .flat_map(|part| match (part, operator) {
                (Self::And(inner), Operator::And) | (Self::Or(inner), Operator::Or) => inner,
                (part, _) => vec![part],
            })
            .collect();
        parts.sort();
        parts.dedup();
        if parts.len() < 2 {
            return parts.pop();
        }

        Some(match operator {
            Operator::And => Self::And(parts),
            Operator::Or => Self::Or(parts),
        })
    }

    pub(crate) fn same_license_set(&self, other: &Self) -> bool {
        let licenses = |expression: &Self| -> BTreeSet<Self> {
            let licenses = expression.single_licenses().into_iter().cloned();
            let without_perl_variant = licenses.map(|license| match license {
                Self::Spdx(id) if id == "Artistic-1.0-Perl" => Self::Spdx("Artistic-1.0".into()),
                license => license,
            });
            without_perl_variant.collect()
        };
        licenses(self) == licenses(other)
    }

    fn single_licenses(&self) -> BTreeSet<&Self> {
        match self {
            Self::And(parts) | Self::Or(parts) => {
                parts.iter().flat_map(Self::single_licenses).collect()
            }
            single => BTreeSet::from([single]),
        }
    }

    fn is_single_license(&self) -> bool {
        !matches!(self, Self::And(_) | Self::Or(_))
    }

    pub(crate) fn contains_all_licenses_of(&self, other: &Self) -> bool {
        let own = self.single_licenses();
        other.single_licenses().into_iter().all(|other| {
            own.iter().any(|own| match own {
                Self::With { license, .. } => {
                    let license = Self::Spdx(license.clone());
                    *own == other || license == *other || license.same_gnu_license(other)
                }
                own => *own == other || own.same_gnu_license(other),
            })
        })
    }

    pub(crate) fn same_gnu_license(&self, other: &Self) -> bool {
        let family = |license: &Self| {
            let Self::Spdx(id) = license else {
                return None;
            };
            let family = id
                .strip_suffix("-only")
                .or_else(|| id.strip_suffix("-or-later"))?;
            ["GPL-", "LGPL-", "AGPL-"]
                .iter()
                .any(|prefix| family.starts_with(prefix))
                .then(|| family.to_owned())
        };
        family(self).is_some_and(|own| family(other) == Some(own))
    }

    pub fn custom_license_ids_without_text(
        &self,
        is_custom_license: &impl Fn(&str) -> bool,
    ) -> Vec<&str> {
        match self {
            Self::Spdx(_) => Vec::new(),
            Self::Reference(id) if is_unknown_license_ref(id) && !is_custom_license(id) => vec![id],
            Self::Reference(_) => Vec::new(),
            Self::With { license, exception } => [license, exception]
                .into_iter()
                .map(String::as_str)
                .filter(|id| is_unknown_license_ref(id))
                .collect(),
            Self::And(parts) | Self::Or(parts) => parts
                .iter()
                .flat_map(|part| part.custom_license_ids_without_text(is_custom_license))
                .collect(),
        }
    }

    pub(crate) fn license_ref_ids(&self) -> Vec<&str> {
        match self {
            Self::Reference(id) => vec![id],
            Self::And(parts) | Self::Or(parts) => {
                parts.iter().flat_map(Self::license_ref_ids).collect()
            }
            Self::Spdx(_) | Self::With { .. } => Vec::new(),
        }
    }
}

impl fmt::Display for LicenseExpression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (parts, operator) = match self {
            Self::Spdx(id) | Self::Reference(id) => return f.write_str(id),
            Self::With { license, exception } => return write!(f, "{license} WITH {exception}"),
            Self::And(parts) => (parts, " AND "),
            Self::Or(parts) => (parts, " OR "),
        };
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                f.write_str(operator)?;
            }
            match (self, part) {
                (Self::And(_), Self::Or(_)) => write!(f, "({part})")?,
                _ => write!(f, "{part}")?,
            }
        }
        Ok(())
    }
}

impl FromStr for LicenseExpression {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() > MAX_EXPRESSION_BYTES {
            return Err(format!(
                "a license expression has more than {MAX_EXPRESSION_BYTES} bytes"
            ));
        }
        if parenthesis_depth(text) > MAX_PARENTHESIS_DEPTH {
            return Err(format!(
                "more than {MAX_PARENTHESIS_DEPTH} nested parentheses"
            ));
        }

        let parsed = Expression::parse_mode(text, PARSE_MODE)
            .map_err(|e| format!("{} at character {}", e.reason, e.span.start + 1))?;
        let mut operands = Vec::new();
        for node in parsed.iter() {
            match node {
                ExprNode::Req(requirement) => {
                    operands.push(requirement_to_expression(&requirement.req)?);
                }
                ExprNode::Op(operator) => {
                    let pair = operands.split_off(operands.len().saturating_sub(2));
                    operands.extend(Self::combine_expressions_with_operator(pair, *operator));
                }
            }
        }
        operands
            .pop()
            .ok_or_else(|| "empty license expression".to_owned())
    }
}

pub type DetectedLicense = (LicenseExpression, f32);

#[derive(Default)]
pub struct LicenseDetector {
    compared_texts: Mutex<Vec<(TextData, Option<DetectedLicense>)>>,
}

impl LicenseDetector {
    pub fn detect_license(&self, text: &str) -> Option<DetectedLicense> {
        let text = TextData::from(text).without_text();
        let compared = || {
            self.compared_texts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        if let Some((_, license)) = compared()
            .iter()
            .find(|(known, _)| known.ngram_matches(&text))
        {
            return license.clone();
        }
        let license = find_known_license(&text);
        compared().push((text, license.clone()));
        license
    }
}

fn find_known_license(text: &TextData) -> Option<DetectedLicense> {
    let closest = KNOWN_LICENSE_TEXTS.analyze(text);
    if closest.score < MIN_LICENSE_CONFIDENCE || closest.license_type != LicenseType::Original {
        return None;
    }
    let license = without_later_versions(closest.name).parse().ok()?;
    Some((license, closest.score))
}

fn without_later_versions(id: &str) -> &str {
    let family = ["+", "-or-later", "-only", "-no-invariants", "-invariants"]
        .iter()
        .fold(id, |id, suffix| id.strip_suffix(suffix).unwrap_or(id));
    spdx::license_id(&format!("{family}-only")).map_or(id, |only| only.name)
}

fn collect_license_names(value: &Value) -> Vec<String> {
    match value {
        Value::String(name) => vec![name.clone()],
        Value::Array(licenses) => licenses.iter().flat_map(collect_license_names).collect(),
        Value::Object(fields) => {
            let parts: Vec<String> = ["licenses", "license", "exception"]
                .iter()
                .filter_map(|name| fields.get(*name))
                .flat_map(collect_license_names)
                .collect();
            if !parts.is_empty() {
                return parts;
            }
            ["spdxId", "shortName", "fullName"]
                .iter()
                .find_map(|name| fields.get(*name)?.as_str())
                .map(|name| vec![name.to_owned()])
                .unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

fn parenthesis_depth(text: &str) -> usize {
    let mut depth = 0usize;
    let mut deepest = 0;
    for character in text.chars() {
        match character {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        deepest = deepest.max(depth);
    }
    deepest
}

pub(crate) fn is_unknown_license_ref(id: &str) -> bool {
    let scancode_name = id.strip_prefix("LicenseRef-scancode-");
    !scancode_name.is_some_and(|name| SCANCODE_LICENSE_NAME_BY_ID.contains_key(name))
        && ["LicenseRef-", "AdditionRef-", "DocumentRef-"]
            .iter()
            .any(|prefix| id.starts_with(prefix))
}

pub(crate) fn common_license_spdx_id(name: &str) -> Option<&'static str> {
    let name = name.to_lowercase();
    let words = name.split(|character: char| {
        character.is_whitespace() || matches!(character, '-' | '_' | ',' | '"')
    });
    let words = words.filter(|word| !matches!(*word, "" | "the" | "license" | "licence"));
    let name = words.collect::<Vec<_>>().join(" ");
    NON_SPDX_LICENSE_NAMES_TO_SPDX_IDS
        .iter()
        .find(|(common, _)| *common == name)
        .map(|(_, id)| *id)
}

fn replace_deprecated_spdx_id(id: &str) -> (&str, Option<&'static str>) {
    let (family, or_later) = match id.strip_suffix('+') {
        Some(family) => (family, true),
        None => (id, false),
    };
    if let Some(current) = spdx::gnu_license_id(family, or_later) {
        return (current.name, None);
    }
    REPLACED_SPDX_LICENSES
        .iter()
        .find(|(old, ..)| *old == id)
        .map_or((id, None), |(_, license, exception)| (*license, *exception))
}

fn requirement_to_expression(requirement: &LicenseReq) -> Result<LicenseExpression, String> {
    let license = requirement.license.to_string();
    let exception = requirement.addition.as_ref().map(ToString::to_string);
    let (old_exception, current_exception) = REPLACED_SPDX_EXCEPTION;
    let exception = exception.map(|id| match id == old_exception {
        true => current_exception.to_owned(),
        false => id,
    });

    if matches!(&requirement.license, LicenseItem::Spdx { id, .. } if id.name == "NOASSERTION") {
        return Err(format!("`{license}` is not a license"));
    }
    let is_name_missing = [Some(&license), exception.as_ref()]
        .into_iter()
        .flatten()
        .flat_map(|id| id.split(':'))
        .any(|id| matches!(id, "LicenseRef-" | "AdditionRef-" | "DocumentRef-"));
    if is_name_missing {
        return Err(
            "a `LicenseRef-`, `AdditionRef-` or `DocumentRef-` prefix has no name after it"
                .to_owned(),
        );
    }
    if let LicenseItem::Other(reference) = &requirement.license
        && let Some(id) = reference.lic_ref.strip_prefix("scancode-")
        && !SCANCODE_LICENSE_NAME_BY_ID.contains_key(id)
    {
        return Err(format!("`{license}` is not in the ScanCode LicenseDB"));
    }

    let (license, exception) = match (replace_deprecated_spdx_id(&license), exception) {
        ((current, None), exception) => (current.to_owned(), exception),
        ((current, Some(contained)), None) => (current.to_owned(), Some(contained.to_owned())),
        ((_, Some(_)), exception) => (license, exception),
    };
    Ok(match (exception, &requirement.license) {
        (Some(exception), _) => LicenseExpression::With { license, exception },
        (None, LicenseItem::Spdx { .. }) => LicenseExpression::Spdx(license),
        (None, LicenseItem::Other(_)) => LicenseExpression::Reference(license),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn detect_license(text: &str) -> Option<DetectedLicense> {
        LicenseDetector::default().detect_license(text)
    }

    fn parse(text: &str) -> LicenseExpression {
        text.parse()
            .unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    #[test]
    fn a_common_license_name_has_an_spdx_id() {
        for (name, id) in [
            ("New BSD", "BSD-3-Clause"),
            ("New-BSD", "BSD-3-Clause"),
            ("3-Clause BSD License", "BSD-3-Clause"),
            ("Simplified BSD License", "BSD-2-Clause"),
            ("Apache 2.0", "Apache-2.0"),
            ("Apache-2", "Apache-2.0"),
            ("Apache License 2.0", "Apache-2.0"),
            ("Apache License, Version 2.0", "Apache-2.0"),
            ("The MIT License", "MIT"),
            ("ISC License", "ISC"),
            ("MPL 2.0", "MPL-2.0"),
            ("Mozilla Public License 2.0", "MPL-2.0"),
            ("GPLv3+", "GPL-3.0-or-later"),
            ("BSD", "nothing"),
            ("BSD License", "nothing"),
            ("BSD-like", "nothing"),
            ("Apache", "nothing"),
            ("GPLv3", "nothing"),
            ("LGPL", "nothing"),
            ("Mozilla Public License", "nothing"),
            ("MIT and New BSD", "nothing"),
            ("License", "nothing"),
            ("", "nothing"),
        ] {
            let found = common_license_spdx_id(name);
            assert_eq!(found.unwrap_or("nothing"), id, "{name}");
        }
    }

    #[test]
    fn every_id_for_a_common_license_name_is_valid_and_current() {
        for (name, id) in NON_SPDX_LICENSE_NAMES_TO_SPDX_IDS {
            let license: LicenseExpression = id.parse().unwrap();
            assert_eq!(license, LicenseExpression::Spdx(id.to_owned()), "{name}");
        }
    }

    #[test]
    fn deprecated_identifiers_are_replaced_as_the_spdx_list_says() {
        for (old, current) in [
            ("GPL-2.0", "GPL-2.0-only"),
            ("GPL-2.0+", "GPL-2.0-or-later"),
            ("LGPL-2.1", "LGPL-2.1-only"),
            ("LGPL-3.0+", "LGPL-3.0-or-later"),
            ("AGPL-1.0", "AGPL-1.0-only"),
            ("AGPL-3.0", "AGPL-3.0-only"),
            ("GFDL-1.3", "GFDL-1.3-only"),
            ("GFDL-1.3+", "GFDL-1.3-or-later"),
            ("StandardML-NJ", "SMLNJ"),
            (
                "GPL-2.0-with-classpath-exception",
                "GPL-2.0-only WITH Classpath-exception-2.0",
            ),
            (
                "GPL-3.0-with-GCC-exception",
                "GPL-3.0-only WITH GCC-exception-3.1",
            ),
            (
                "GPL-2.0 WITH Classpath-exception-2.0",
                "GPL-2.0-only WITH Classpath-exception-2.0",
            ),
            ("BSD-2-Clause OR LGPL-2.1", "BSD-2-Clause OR LGPL-2.1-only"),
            ("GPL-2.0 AND GPL-2.0-only", "GPL-2.0-only"),
            (
                "MIT AND (GPL-3.0+ OR GPL-2.0-with-font-exception)",
                "MIT AND (GPL-3.0-or-later OR GPL-2.0-only WITH Font-exception-2.0)",
            ),
            ("bzip2-1.0.5", "bzip2-1.0.6"),
            (
                "LGPL-2.1 WITH Nokia-Qt-exception-1.1",
                "LGPL-2.1-only WITH Qt-LGPL-exception-1.1",
            ),
            (
                "MIT OR LGPL-2.1-only WITH Nokia-Qt-exception-1.1",
                "MIT OR LGPL-2.1-only WITH Qt-LGPL-exception-1.1",
            ),
            ("Apache-2.0+", "Apache-2.0+"),
            ("Net-SNMP", "Net-SNMP"),
            ("BSD-2-Clause-FreeBSD", "BSD-2-Clause-FreeBSD"),
        ] {
            assert_eq!(parse(old), parse(current), "{old}");
            assert_eq!(parse(old).to_string(), current);
        }
    }

    #[test]
    fn every_replacement_is_a_current_identifier() {
        for (old, license, exception) in REPLACED_SPDX_LICENSES {
            assert!(spdx::license_id(old).is_some_and(|id| id.is_deprecated()));
            assert!(spdx::license_id(license).is_some_and(|id| !id.is_deprecated()));
            assert!(
                exception.is_none_or(|id| {
                    spdx::exception_id(id).is_some_and(|id| !id.is_deprecated())
                })
            );
        }
    }

    #[test]
    fn only_deprecated_identifiers_without_an_equal_successor_stay() {
        let is_deprecated = |flags| flags & spdx::flags::IS_DEPRECATED != 0;
        let licenses = spdx::identifiers::LICENSES.iter();
        let deprecated = licenses.filter(|license| is_deprecated(license.flags));
        let kept: Vec<&str> = deprecated
            .map(|license| license.name)
            .filter(|name| parse(name).to_string() == *name)
            .collect();
        assert_eq!(kept, ["BSD-2-Clause-FreeBSD", "Net-SNMP"]);

        let exceptions = spdx::identifiers::EXCEPTIONS.iter();
        for exception in exceptions.filter(|exception| is_deprecated(exception.flags)) {
            let expression = format!("LGPL-2.1-only WITH {}", exception.name);
            assert_ne!(parse(&expression).to_string(), expression);
        }
    }

    #[test]
    fn a_nixpkgs_plus_of_a_gnu_license_means_or_later() {
        for id in ["GPL-2.0", "GPL-2.0-only"] {
            let plus = json!({"licenseType": "plus", "operator": "+", "license": {"spdxId": id}});
            assert_eq!(
                LicenseExpression::from_nix_meta(&plus),
                NixMetaLicense::Expression(parse("GPL-2.0-or-later"))
            );
        }
    }

    #[test]
    fn only_and_or_later_are_versions_of_the_same_gnu_license() {
        for (one, other, expected) in [
            ("GPL-3.0-only", "GPL-3.0-or-later", true),
            ("GPL-3.0", "GPL-3.0+", true),
            ("LGPL-2.1-or-later", "LGPL-2.1-only", true),
            ("AGPL-3.0-only", "AGPL-3.0-or-later", true),
            ("GPL-2.0-only", "GPL-3.0-or-later", false),
            ("GPL-3.0-only", "LGPL-3.0-or-later", false),
            ("GFDL-1.3-only", "GFDL-1.3-or-later", false),
            ("GPL-3.0-only", "GPL-3.0-or-later AND MIT", false),
            (
                "GPL-3.0-only",
                "GPL-3.0-or-later WITH GCC-exception-3.1",
                false,
            ),
            ("MIT", "MIT", false),
        ] {
            assert_eq!(
                parse(one).same_gnu_license(&parse(other)),
                expected,
                "{one} and {other}"
            );
        }
    }

    #[test]
    fn every_nixpkgs_license_form_is_read() {
        let mit = json!({"spdxId": "MIT"});
        let asl = json!({"spdxId": "Apache-2.0"});
        let read = |v: Value| match LicenseExpression::from_nix_meta(&v) {
            NixMetaLicense::Expression(e) => e.to_string(),
            other => panic!("{other:?}"),
        };
        assert_eq!(read(mit.clone()), "MIT");
        assert_eq!(read(json!("MIT")), "MIT");
        assert_eq!(read(json!([mit])), "MIT");
        assert_eq!(read(json!([mit, mit])), "MIT");
        assert_eq!(
            LicenseExpression::from_nix_meta(&json!([mit, asl])),
            NixMetaLicense::LicenseList(parse("Apache-2.0 AND MIT"))
        );
        let both = json!({"licenseType": "compound", "operator": "AND", "licenses": [mit, asl]});
        assert_eq!(read(json!([both])), "Apache-2.0 AND MIT");
        assert_eq!(
            read(json!([both, {"spdxId": "ISC"}])),
            "Apache-2.0 AND ISC AND MIT"
        );
        assert_eq!(read(json!(["MIT AND Apache-2.0"])), "Apache-2.0 AND MIT");
        let either = json!({"licenseType": "compound", "operator": "OR", "licenses": [mit, asl]});
        assert_eq!(
            read(json!([either, {"spdxId": "ISC"}])),
            "ISC AND (Apache-2.0 OR MIT)"
        );
        assert_eq!(
            read(
                json!({"licenseType": "compound", "operator": "OR", "licenses": [{"spdxId": "Unlicense"}, {"spdxId": "MIT"}]})
            ),
            "MIT OR Unlicense"
        );
        assert_eq!(
            read(
                json!({"licenseType": "exception", "operator": "WITH", "license": {"spdxId": "GPL-2.0-only"}, "exception": {"spdxId": "Classpath-exception-2.0"}})
            ),
            "GPL-2.0-only WITH Classpath-exception-2.0"
        );
        assert_eq!(
            read(
                json!({"licenseType": "plus", "operator": "+", "license": {"spdxId": "EUPL-1.1"}})
            ),
            "EUPL-1.1+"
        );
    }

    #[test]
    fn expressions_over_the_same_licenses_are_found() {
        for (one, other, expected) in [
            ("MIT AND Apache-2.0", "MIT OR Apache-2.0", true),
            ("GPL-3.0 AND MIT", "MIT OR GPL-3.0-only", true),
            ("ISC AND MIT AND Zlib", "ISC AND (MIT OR Zlib)", true),
            (
                "Artistic-1.0 AND GPL-1.0-or-later",
                "Artistic-1.0-Perl OR GPL-1.0-or-later",
                true,
            ),
            ("Artistic-1.0-Perl", "Artistic-2.0", false),
            ("MIT AND Apache-2.0", "MIT", false),
            ("MIT AND Apache-2.0", "MIT OR Apache-2.0 OR ISC", false),
            ("MIT AND GPL-3.0-only", "MIT OR GPL-3.0-or-later", false),
            (
                "MIT AND Apache-2.0",
                "MIT OR Apache-2.0 WITH LLVM-exception",
                false,
            ),
        ] {
            assert_eq!(
                parse(one).same_license_set(&parse(other)),
                expected,
                "{one} and {other}"
            );
        }
    }

    #[test]
    fn a_nixpkgs_name_without_spdx_id_is_not_a_license() {
        assert_eq!(
            LicenseExpression::from_nix_meta(&json!({"shortName": "unfree"})),
            NixMetaLicense::NameOnly("unfree".into())
        );
        assert_eq!(
            LicenseExpression::from_nix_meta(&json!([{"spdxId": "MIT"}, {"shortName": "unfree"}])),
            NixMetaLicense::NameOnly("MIT, unfree".into())
        );
        assert_eq!(
            LicenseExpression::from_nix_meta(&Value::Null),
            NixMetaLicense::Missing
        );
        assert_eq!(
            LicenseExpression::from_nix_meta(&json!([])),
            NixMetaLicense::Missing
        );
    }

    #[test]
    fn a_nixpkgs_exception_never_applies_to_one_part_of_a_compound_license() {
        let either = json!({"licenseType": "compound", "operator": "OR", "licenses": [{"spdxId": "MIT"}, {"spdxId": "GPL-2.0-only"}]});
        let value = json!({"licenseType": "exception", "operator": "WITH", "license": either, "exception": {"spdxId": "Classpath-exception-2.0"}});
        assert_eq!(
            LicenseExpression::from_nix_meta(&value),
            NixMetaLicense::NameOnly("MIT, GPL-2.0-only, Classpath-exception-2.0".into())
        );
    }

    #[test]
    fn every_license_of_the_web_app_is_known_here() {
        let read_list = |name: &str| {
            std::fs::read_to_string(format!(
                "{}/../../frontend/src/app/shared/spdx-license-search-box/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap()
        };
        assert!(
            read_list("scancode-licenses.json") == include_str!("scancode-licenses.json"),
            "scripts/update-license-list.sh writes both files"
        );
        let spdx: Value = serde_json::from_str(&read_list("spdx-licenses.json")).unwrap();
        let ids = |kind: &str| spdx[kind].as_object().unwrap().keys();
        let expressions = ids("licenses")
            .cloned()
            .chain(ids("exceptions").map(|exception| format!("GPL-2.0-only WITH {exception}")));
        let unknown: Vec<String> = expressions
            .filter(|expression| expression.parse::<LicenseExpression>().is_err())
            .collect();
        assert_eq!(unknown, Vec::<String>::new());
    }

    #[test]
    fn a_scancode_id_must_exist() {
        assert_eq!(
            "LicenseRef-scancode-issl-2018"
                .parse::<LicenseExpression>()
                .expect("known")
                .to_string(),
            "LicenseRef-scancode-issl-2018"
        );
        assert!(
            "LicenseRef-scancode-does-not-exist"
                .parse::<LicenseExpression>()
                .is_err()
        );
    }

    #[test]
    fn an_or_inside_an_and_keeps_its_parentheses() {
        let e: LicenseExpression = "MIT AND (Apache-2.0 OR LicenseRef-acme-eula)"
            .parse()
            .expect("valid");
        assert_eq!(
            e.to_string(),
            "MIT AND (Apache-2.0 OR LicenseRef-acme-eula)"
        );
        assert!("MIT AND".parse::<LicenseExpression>().is_err());
    }

    #[test]
    fn equal_licenses_give_equal_text() {
        for (text, expected) in [
            ("MIT", "MIT"),
            ("(MIT AND MIT)", "MIT"),
            ("MIT and Apache-2.0", "Apache-2.0 AND MIT"),
            ("Zlib OR (MIT OR ISC)", "ISC OR MIT OR Zlib"),
            ("(ISC AND MIT) OR (MIT AND ISC)", "ISC AND MIT"),
            ("ISC OR MIT AND Apache-2.0", "ISC OR Apache-2.0 AND MIT"),
            ("GPL-2.0+", "GPL-2.0-or-later"),
            (
                "LicenseRef-a WITH LLVM-exception",
                "LicenseRef-a WITH LLVM-exception",
            ),
            (
                "MIT WITH AdditionRef-acme OR DocumentRef-d:LicenseRef-a",
                "DocumentRef-d:LicenseRef-a OR MIT WITH AdditionRef-acme",
            ),
        ] {
            let expression = parse(text);
            assert_eq!(expression.to_string(), expected);
            assert_eq!(parse(expected), expression);
        }
    }

    #[test]
    fn text_that_names_no_license_is_refused() {
        for (text, expected) in [
            ("", "empty expression at character 1"),
            ("MIT OR mit", "unknown term at character 8"),
            ("NOASSERTION", "`NOASSERTION` is not a license"),
            ("NOASSERTION+", "`NOASSERTION+` is not a license"),
            (
                "LicenseRef-",
                "a `LicenseRef-`, `AdditionRef-` or `DocumentRef-` prefix has no name after it",
            ),
            (
                "LicenseRef-scancode-foo",
                "`LicenseRef-scancode-foo` is not in the ScanCode LicenseDB",
            ),
        ] {
            assert_eq!(text.parse::<LicenseExpression>().expect_err(text), expected);
        }
        let nested = format!("{}MIT{}", "(".repeat(1000), ")".repeat(1000));
        assert_eq!(
            nested.parse::<LicenseExpression>().expect_err("too deep"),
            "more than 64 nested parentheses"
        );
    }

    #[test]
    fn a_changed_copyright_line_does_not_hide_the_mit_text() {
        let text = include_str!("../fixtures/licenses/mit-acme.txt");
        let (license, confidence) = detect_license(text).expect("detected");
        assert_eq!(license.to_string(), "MIT");
        assert!(confidence >= 0.9);
        assert!(detect_license("All rights reserved by Acme.").is_none());
        assert!(detect_license("").is_none());
    }

    #[test]
    fn texts_with_different_copyright_lines_are_compared_once() {
        let mit = include_str!("../fixtures/licenses/mit-acme.txt");
        let gpl = KNOWN_LICENSE_TEXTS
            .get_original("GPL-2.0+")
            .expect("known")
            .lines()
            .join("\n");
        let detector = LicenseDetector::default();
        let detect = |text: &str| detector.detect_license(text).expect("detected");
        let first = detect(mit);
        assert_eq!(detect(&mit.replace("Acme", "Example")), first);
        assert_eq!(detect(&gpl).0.to_string(), "GPL-2.0-only");
        assert_eq!(detector.compared_texts.lock().expect("unlocked").len(), 2);
    }

    #[test]
    fn an_overlong_text_is_refused() {
        let long = vec!["MIT"; 3000].join(" AND ");
        assert_eq!(
            long.parse::<LicenseExpression>().expect_err("too long"),
            "a license expression has more than 16384 bytes"
        );
    }

    #[test]
    fn a_short_license_notice_is_not_a_license_text() {
        for (version, name) in [
            ("2.1", "GNU Lesser General Public License"),
            ("3", "GNU Lesser General Public License"),
            ("3", "GNU General Public License"),
        ] {
            let notice = format!(
                "This program is free software; you can redistribute it and/or\n\
                 modify it under the terms of the {name} as published by\n\
                 the Free Software Foundation; either version {version} of the License, or\n\
                 (at your option) any later version.\n\n\
                 This program is distributed in the hope that it will be useful,\n\
                 but WITHOUT ANY WARRANTY; without even the implied warranty of\n\
                 MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the\n\
                 {name} for more details.\n\n\
                 You should have received a copy of the {name}\n\
                 along with this program. If not, see <https://www.gnu.org/licenses/>.\n"
            );
            assert_eq!(detect_license(&notice), None, "{name} {version}");
        }
    }

    #[test]
    fn a_gnu_license_text_alone_does_not_allow_later_versions() {
        for (known, expected) in [
            ("GPL-3.0-or-later", "GPL-3.0-only"),
            ("GPL-1.0+", "GPL-1.0-only"),
            ("GPL-2.0+", "GPL-2.0-only"),
            ("GPL-3.0+", "GPL-3.0-only"),
            ("LGPL-3.0+", "LGPL-3.0-only"),
            ("LGPL-2.1-or-later", "LGPL-2.1-only"),
            ("GFDL-1.3-invariants-or-later", "GFDL-1.3-only"),
        ] {
            let text = KNOWN_LICENSE_TEXTS
                .get_original(known)
                .expect(known)
                .lines()
                .join("\n");
            let (license, _) = detect_license(&text).expect(known);
            assert_eq!(license.to_string(), expected);
        }
    }
}
