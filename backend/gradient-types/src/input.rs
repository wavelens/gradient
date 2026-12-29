/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result as AnyhowResult;
pub use gradient_api_types::repository_login_removal::{
    redact_credentials, redact_credentials_in_text,
};
use std::net::{SocketAddr, ToSocketAddrs};
use thiserror::Error;

pub use gradient_api_types::index_and_display_names::{
    IndexOrDisplayNameValidationError, MAX_SLUG_NAME_CHARACTER_COUNT, RESERVED_TASK_NAMES,
    check_index_name, check_task_name, validate_display_name,
};

use crate::consts::*;
pub use crate::fetch_source_allowlist_and_request_validation::{
    check_allowed_uri_prefix_has_remote_nix_scheme, check_flake_input_override_is_remote,
};
use crate::repository_address::AddressParts;

#[derive(Debug, Clone, Error, PartialEq)]
pub enum InputError {
    #[error(transparent)]
    InvalidName(#[from] IndexOrDisplayNameValidationError),
    #[error(
        "Repository URL contains login information. Remove the username and password from the URL and add them to the project's Git credentials."
    )]
    RepositoryUrlHasCredentials,
    #[error("Port {port} is out of range {start}-{end}", port = .0, start = PORT_RANGE.start(), end = PORT_RANGE.end())]
    PortOutOfRange(i32),
    #[error("Invalid address: {0}")]
    InvalidAddress(String),
    #[error("`{0}` is not a port number")]
    InvalidPortNumber(String),
    #[error("Port not in range {start}-{end}", start = PORT_RANGE.start(), end = PORT_RANGE.end())]
    PortNotInRange,
    #[error("Invalid hex string")]
    InvalidHexString,
    #[error("Commit hash must be 40 characters long")]
    InvalidCommitHashLength,
    #[error("URLs pointing to local files are not allowed")]
    LocalFileUrlNotAllowed,
    #[error("Invalid repository URL; use {forms}", forms = REPOSITORY_URL_FORMS)]
    InvalidRepositoryUrl,
    #[error(
        "This repository address has two host interpretations. Use exactly one `@` before the path. Write another `@` as `%40` in the username of a `ssh://` address. Do not include backslashes, square brackets around the name, or percent-encoded characters in the host. Do not include `@[` in the path. Use {forms}.",
        forms = REPOSITORY_URL_FORMS
    )]
    RepositoryUrlAmbiguous,
    #[error(
        "`{scheme}://` expects a port number after the host, not `{port}`; drop `{scheme}://` for the `host:path` form or use {forms}",
        forms = REPOSITORY_URL_FORMS
    )]
    RepositoryUrlPortInvalid { scheme: String, port: String },
    #[error("Flake directory `{0}` must be a relative path inside the repository")]
    InvalidFlakeDir(String),
    #[error(
        "The task repository URL can't accept query key `{0}`. Use only `dir` and `submodules`."
    )]
    UnsupportedRepositoryQuery(String),
    #[error(
        "The repository URL query `submodules={0}` must be `submodules=1` to fetch git submodules and `submodules=0` to skip them."
    )]
    InvalidSubmodulesValue(String),
    #[error("The URL of submodule `{0}` can resolve above the server root of the relative target")]
    SubmoduleUrlLeavesServerRoot(String),
    #[error("Keep the allowed URL prefix `{0}` non-empty and without whitespace")]
    ExtraAllowedUrlPrefixEmptyOrWhitespace(String),
    #[error("Evaluation wildcard cannot have leading or trailing whitespace")]
    EvaluationWildcardWhitespace,
    #[error("Evaluation wildcard cannot have consecutive commas")]
    EvaluationWildcardConsecutiveCommas,
    #[error("Evaluation wildcard cannot have whitespace")]
    EvaluationWildcardInternalWhitespace,
    #[error("Evaluation wildcard cannot be empty")]
    EvaluationWildcardEmpty,
    #[error("Evaluation wildcard cannot start with a period")]
    EvaluationWildcardStartsWithPeriod,
    #[error("Evaluation wildcard pattern cannot be a bare special character (`!`, `*`, or `**`)")]
    EvaluationWildcardBareSpecialChar,
    #[error("Exclusion patterns cannot contain wildcard segments (`*` or `**`)")]
    EvaluationWildcardExclusionWildcard,
    #[error(
        "Evaluation wildcard cannot use `#`; pick `*` for a single level or `**` for nested outputs"
    )]
    EvaluationWildcardHashRemoved,
    #[error("Empty path in manifest")]
    ManifestPathEmpty,
    #[error("Invalid path (null byte): {0}")]
    ManifestPathNullByte(String),
    #[error("Absolute path: {0}")]
    ManifestPathAbsolute(String),
    #[error("Invalid path component in: {0}")]
    ManifestPathInvalidComponent(String),
    #[error("Hash must be 64-char lowercase hex: {0}")]
    Blake3HashInvalid(String),
    #[error("input_name must match ^[A-Za-z_][A-Za-z0-9_-]*$")]
    FlakeInputNameInvalid,
    #[error(
        "override-input '{input_name}': '{flake_ref}' is not a remote flake reference. Use one of these schemes: github, gitlab, sourcehut, git+https, git+http, git+ssh, git, hg+https, hg+ssh, https, http, or flake:<id>."
    )]
    FlakeRefNotRemote {
        input_name: String,
        flake_ref: String,
    },
    #[error("Invalid fetch request: {0}")]
    InvalidFetchRequest(String),
    #[error(
        "The type `{0}` isn't valid for a fetch input. Use github, gitlab, sourcehut, git, hg, tarball or file."
    )]
    InputTypeNotAllowed(String),
    #[error(
        "Fetch URL `{0}` isn't allowed. Use a remote URL that includes a host, such as a `https://` URL."
    )]
    NotAllowedUrl(String),
    #[error(
        "A fetch input can't have the `path` attribute, because it can only take a local file."
    )]
    InputPathNamesLocalFile,
    #[error("Set the `{0}` attribute of the fetch input to a string, integer, or boolean value.")]
    AttributeValueIsNotStringIntegerOrBoolean(String),
    #[error("Host `{0}` in the fetch input isn't a hostname")]
    InvalidHost(String),
    #[error("`{0}` is not exactly one path in the Nix store")]
    NotExactlyOneStorePath(String),
    #[error("Rejected flake.lock input `{input}`: {reason}")]
    FlakeLockNodeValidationFailed {
        input: String,
        reason: Box<InputError>,
    },
    #[error("Relative path input `{0}` points outside its source tree")]
    RelativePathLeavesSourceTree(String),
    #[error("Invalid flake.lock: {0}")]
    FlakeLockNotValidJsonOrMissingNodes(String),
    #[error(
        "Start the allowed URL prefix `{0}` with a remote Nix scheme such as github:, git+https: or https:."
    )]
    AllowedUriPrefixNotRemoteNixScheme(String),
    #[error("Username cannot be empty")]
    UsernameEmpty,
    #[error("Username must be at least 3 characters long")]
    UsernameTooShort,
    #[error("Username cannot exceed 50 characters")]
    UsernameTooLong,
    #[error("Username can only contain letters, numbers, dots, underscores and hyphens")]
    UsernameInvalidCharacters,
    #[error("Username cannot start or end with a dot, underscore, or hyphen")]
    UsernameInvalidStartEnd,
    #[error("Username cannot contain consecutive special characters")]
    UsernameConsecutiveSpecialChars,
    #[error(
        "Use 2 to 128 characters for a username. Allowed characters are ASCII letters, digits, `.`, `_`, `-` and `@`. Start and end with a letter or digit."
    )]
    UsernameInvalidFormat,
    #[error("This username is reserved and cannot be used")]
    UsernameReserved,
    #[error("Email address is invalid")]
    EmailAddressNotValid,
    #[error("Password must be at least 8 characters long")]
    PasswordTooShort,
    #[error("Password cannot exceed 128 characters")]
    PasswordTooLong,
    #[error("Password cannot contain the word 'password'")]
    PasswordContainsPassword,
    #[error("Password must contain at least one uppercase letter")]
    PasswordMissingUppercase,
    #[error("Password must contain at least one lowercase letter")]
    PasswordMissingLowercase,
    #[error("Password must contain at least one digit")]
    PasswordMissingDigit,
    #[error("Password must contain at least one special character (!@#$%^&*()_+-=[]{{}}|;:,.<>?)")]
    PasswordMissingSpecialChar,
    #[error("Password cannot contain sequential characters (e.g., 'abcd', '1234')")]
    PasswordSequentialChars,
    #[error("Password cannot contain repeated characters (e.g., 'aaa', '111')")]
    PasswordRepeatedChars,
}

pub fn url_to_addr(host: &str, port: i32) -> AnyhowResult<SocketAddr> {
    let port_usize = port as usize;

    if !PORT_RANGE.contains(&port_usize) {
        return Err(InputError::PortOutOfRange(port).into());
    }

    let uri = format!("{}:{}", host, port);
    let url = uri
        .to_socket_addrs()?
        .next()
        .ok_or(InputError::InvalidAddress(uri))?;
    Ok(url)
}

pub fn port_in_range(s: &str) -> Result<u16, InputError> {
    let port: usize = s
        .parse()
        .map_err(|_| InputError::InvalidPortNumber(s.to_string()))?;

    match u16::try_from(port) {
        Ok(port) if PORT_RANGE.contains(&usize::from(port)) => Ok(port),
        _ => Err(InputError::PortNotInRange),
    }
}

pub fn hex_to_vec(s: &str) -> Result<Vec<u8>, InputError> {
    if !s.len().is_multiple_of(2) {
        return Err(InputError::InvalidHexString);
    }

    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| InputError::InvalidHexString))
        .collect()
}

pub fn vec_to_hex(v: &[u8]) -> String {
    v.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn check_repository_url_is_ssh(url: &str) -> bool {
    AddressParts::parse_address(url).is_ok_and(|address| {
        address
            .scheme
            .is_none_or(|scheme| matches!(scheme, "ssh" | "git+ssh"))
    })
}

/// Startup callers must propagate the error to `init_state` for a clean exit. Per-request
/// callers must map it to a 5xx. A transient filesystem hiccup must never tear down the
/// running server.
pub fn load_secret(f: &str) -> anyhow::Result<super::secret::SecretString> {
    let s = std::fs::read_to_string(f)
        .map_err(|e| anyhow::anyhow!("Failed to read secret file '{}': {}", f, e))?;

    let cleaned = s.trim().replace(char::from(25), "");

    if cleaned.is_empty() {
        anyhow::bail!("Secret file '{}' is empty or contains only whitespace", f);
    }

    Ok(super::secret::SecretString::new(cleaned))
}

/// Plain text passwords are used as-is. Content shorter than 16 bytes is falling back to
/// base64 decoding for backwards compatibility.
pub fn load_secret_bytes(f: &str) -> anyhow::Result<super::secret::SecretBytes> {
    use base64::{Engine, engine::general_purpose};

    let secret_str = load_secret(f)?;
    let as_bytes = secret_str.expose().as_bytes();

    if as_bytes.len() >= 16 {
        return Ok(super::secret::SecretBytes::new(as_bytes.to_vec()));
    }

    match general_purpose::STANDARD.decode(secret_str.expose()) {
        Ok(decoded) if decoded.len() >= 16 => Ok(super::secret::SecretBytes::new(decoded)),
        Ok(decoded) => anyhow::bail!(
            "Secret file '{}' decoded from base64 but is too short ({} bytes). Secrets should be at least 16 bytes.",
            f,
            decoded.len()
        ),
        Err(_) => anyhow::bail!(
            "Secret file '{}' is too short ({} bytes). Secrets should be at least 16 bytes as plain text, or base64-encoded.",
            f,
            as_bytes.len()
        ),
    }
}

pub fn validate_username(username: &str) -> Result<(), InputError> {
    if username.is_empty() {
        return Err(InputError::UsernameEmpty);
    }

    if username.len() < 3 {
        return Err(InputError::UsernameTooShort);
    }

    if username.len() > 50 {
        return Err(InputError::UsernameTooLong);
    }

    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || is_username_separator(c))
    {
        return Err(InputError::UsernameInvalidCharacters);
    }

    if username.starts_with(is_username_separator) || username.ends_with(is_username_separator) {
        return Err(InputError::UsernameInvalidStartEnd);
    }

    let separators = username.chars().map(is_username_separator);
    if separators
        .clone()
        .zip(separators.skip(1))
        .any(|pair| pair == (true, true))
    {
        return Err(InputError::UsernameConsecutiveSpecialChars);
    }

    reject_reserved_username(username)
}

fn is_username_separator(c: char) -> bool {
    matches!(c, '.' | '_' | '-')
}

pub fn validate_external_username(username: &str) -> Result<(), InputError> {
    let valid = (2..=128).contains(&username.len())
        && username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '@' || is_username_separator(c))
        && username.starts_with(|c: char| c.is_ascii_alphanumeric())
        && username.ends_with(|c: char| c.is_ascii_alphanumeric());
    if valid {
        Ok(())
    } else {
        Err(InputError::UsernameInvalidFormat)
    }
}

pub fn reject_reserved_username(username: &str) -> Result<(), InputError> {
    let reserved = [
        "admin",
        "root",
        "system",
        "api",
        "www",
        "mail",
        "ftp",
        "test",
        "user",
        "support",
        "help",
        "info",
        "null",
        "undefined",
    ];

    if reserved.contains(&username.to_lowercase().as_str()) {
        return Err(InputError::UsernameReserved);
    }

    Ok(())
}

pub fn validate_email(email: &str) -> Result<(), InputError> {
    if email_address::EmailAddress::is_valid(email) {
        Ok(())
    } else {
        Err(InputError::EmailAddressNotValid)
    }
}

pub fn choose_account_display_name_from_identity_provider(
    provided: Option<&str>,
    username: &str,
) -> String {
    provided
        .filter(|name| validate_display_name(name).is_ok())
        .unwrap_or(username)
        .to_owned()
}

pub fn validate_password(password: &str) -> Result<(), InputError> {
    if password.len() < 8 {
        return Err(InputError::PasswordTooShort);
    }

    if password.len() > 128 {
        return Err(InputError::PasswordTooLong);
    }

    if password.to_lowercase().contains("password") {
        return Err(InputError::PasswordContainsPassword);
    }

    let has_uppercase = password.chars().any(|c| c.is_uppercase());
    let has_lowercase = password.chars().any(|c| c.is_lowercase());
    let has_digit = password.chars().any(|c| c.is_ascii_digit());
    let has_special = password
        .chars()
        .any(|c| "!@#$%^&*()_+-=[]{}|;:,.<>?".contains(c));

    if !has_uppercase {
        return Err(InputError::PasswordMissingUppercase);
    }

    if !has_lowercase {
        return Err(InputError::PasswordMissingLowercase);
    }

    if !has_digit {
        return Err(InputError::PasswordMissingDigit);
    }

    if !has_special {
        return Err(InputError::PasswordMissingSpecialChar);
    }

    if password.chars().collect::<Vec<_>>().windows(4).any(|w| {
        w[0] as u8 + 1 == w[1] as u8 && w[1] as u8 + 1 == w[2] as u8 && w[2] as u8 + 1 == w[3] as u8
    }) {
        return Err(InputError::PasswordSequentialChars);
    }

    if password
        .chars()
        .collect::<Vec<_>>()
        .windows(3)
        .any(|w| w[0] == w[1] && w[1] == w[2])
    {
        return Err(InputError::PasswordRepeatedChars);
    }

    Ok(())
}

pub fn check_url_has_no_login(url: &str) -> Result<(), InputError> {
    match redact_credentials(url) == url {
        true => Ok(()),
        false => Err(InputError::RepositoryUrlHasCredentials),
    }
}

pub fn check_flake_input_override(input_name: &str, flake_ref: &str) -> Result<(), InputError> {
    let mut chars = input_name.chars();
    let name_ok = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');

    if !name_ok {
        return Err(InputError::FlakeInputNameInvalid);
    }
    check_url_has_no_login(flake_ref)?;

    check_flake_input_override_is_remote(input_name, flake_ref)
}

pub fn check_manifest_path(path: &str) -> Result<(), InputError> {
    if path.is_empty() {
        return Err(InputError::ManifestPathEmpty);
    }

    if path.contains('\0') {
        return Err(InputError::ManifestPathNullByte(path.to_string()));
    }

    if path.starts_with('/') {
        return Err(InputError::ManifestPathAbsolute(path.to_string()));
    }

    let has_invalid_component = path
        .split('/')
        .any(|segment| matches!(segment, "" | "." | "..") || segment.eq_ignore_ascii_case(".git"));

    if has_invalid_component {
        return Err(InputError::ManifestPathInvalidComponent(path.to_string()));
    }

    Ok(())
}

pub fn decode_blake3_hex(hash: &str) -> Result<Vec<u8>, InputError> {
    let is_lowercase_hex = hash
        .chars()
        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));

    if hash.len() != 64 || !is_lowercase_hex {
        return Err(InputError::Blake3HashInvalid(hash.to_string()));
    }

    hex_to_vec(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_allowed_url_prefix_must_be_one_non_empty_word() {
        for prefix in ["", "https://a https://b", " https://a", "https://a\n"] {
            assert_eq!(
                check_allowed_uri_prefix_has_remote_nix_scheme(prefix),
                Err(InputError::ExtraAllowedUrlPrefixEmptyOrWhitespace(
                    prefix.to_owned()
                )),
                "{prefix:?}"
            );
        }
    }

    #[test]
    fn accepts_remote_flake_refs() {
        for url in [
            "github:NixOS/nixpkgs",
            "gitlab:group/task",
            "sourcehut:~user/task",
            "git+ssh://git@h/x.git",
            "git+https://h/x.git",
            "git+http://h/x.git",
            "git://h/x.git",
            "https://h/x.tar.gz",
            "http://h/x.tar.gz",
            "flake:nixpkgs",
            "https://h/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-src",
        ] {
            assert!(check_flake_input_override("nixpkgs", url).is_ok(), "{url}");
        }
    }

    #[test]
    fn rejects_local_and_non_remote_refs() {
        for url in [
            "/abs",
            "./rel",
            "~/x",
            "name",
            "path:/home/u/x",
            "path:/nix/store/../../run/x",
            "path:/nix/store/x-source",
            "not a flake url !!",
            "github:a/b c",
        ] {
            assert!(check_flake_input_override("nixpkgs", url).is_err(), "{url}");
        }
    }

    #[test]
    fn rejects_invalid_input_name() {
        assert!(check_flake_input_override("1bad", "github:a/b").is_err());
        assert!(check_flake_input_override("has space", "github:a/b").is_err());
        assert!(check_flake_input_override("", "github:a/b").is_err());
        assert!(check_flake_input_override("ok_name-1", "github:a/b").is_ok());
        assert_eq!(
            check_flake_input_override("private", "git+https://alice:token@h/o/r"),
            Err(InputError::RepositoryUrlHasCredentials)
        );
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(check_manifest_path("../escape").is_err());
        assert!(check_manifest_path("foo/../bar").is_err());
        assert!(check_manifest_path("a/./b").is_err());
    }

    #[test]
    fn rejects_git_data_and_accepts_other_git_files() {
        for path in [".git/config", ".GIT/config", ".git", "module/.git/HEAD"] {
            assert!(check_manifest_path(path).is_err(), "{path}");
        }
        for path in [".gitignore", ".github/ci.yml", "a.git/b"] {
            assert!(check_manifest_path(path).is_ok(), "{path}");
        }
    }

    #[test]
    fn rejects_absolute_and_empty_paths() {
        assert!(check_manifest_path("/absolute").is_err());
        assert!(check_manifest_path("").is_err());
        assert!(check_manifest_path(".").is_err());
    }

    #[test]
    fn rejects_null_bytes() {
        assert!(check_manifest_path("with\0null").is_err());
    }

    #[test]
    fn accepts_normal_nested_paths() {
        assert!(check_manifest_path("flake.nix").is_ok());
        assert!(check_manifest_path("src/main.rs").is_ok());
        assert!(check_manifest_path("a/b/c/d.txt").is_ok());
    }

    #[test]
    fn hash_must_be_64_lowercase_hex() {
        let ok = "a".repeat(64);
        assert!(decode_blake3_hex(&ok).is_ok());
        let too_short = "a".repeat(63);
        assert!(decode_blake3_hex(&too_short).is_err());
        let uppercase = "A".repeat(64);
        assert!(decode_blake3_hex(&uppercase).is_err());
        let non_hex = "g".repeat(64);
        assert!(decode_blake3_hex(&non_hex).is_err());
    }
}
