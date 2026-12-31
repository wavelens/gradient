// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::ProductReleaseId;
use std::error::Error;
use std::{fmt, io};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiErrorDetails {
    pub code: Option<String>,
    pub missing_permissions: Vec<String>,
    pub existing_release: Option<ProductReleaseId>,
    pub published_sboms: Option<u64>,
    pub retry_after_seconds: Option<u64>,
}

#[non_exhaustive]
#[derive(Debug)]
pub enum ConnectorError {
    Api {
        status: reqwest::StatusCode,
        message: String,
        machine_readable_parts: Box<ApiErrorDetails>,
    },
    Unauthorized(Option<String>),
    WebBrowserSignInRequired,
    Transport(reqwest::Error),
    Decode(serde_json::Error),
    Io(io::Error),
    InvalidTaskEvaluationOrBuildArgument(String),
    InvalidPathSegment(String),
    UploadOutcomeUnknown {
        store_path: String,
    },
}

impl ConnectorError {
    pub fn server_error_code(&self) -> Option<&str> {
        match self {
            Self::Api {
                machine_readable_parts,
                ..
            } => machine_readable_parts.code.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn has_status(&self, expected: reqwest::StatusCode) -> bool {
        matches!(self, Self::Api { status, .. } if *status == expected)
    }

    pub fn blocking_sbom_count(&self) -> Option<u64> {
        match self {
            Self::Api {
                machine_readable_parts,
                ..
            } => machine_readable_parts.published_sboms,
            _ => None,
        }
    }

    pub fn is_transient(&self) -> bool {
        match self {
            Self::Transport(e) => !e.is_builder(),
            Self::Api { status, .. } => {
                status.is_server_error() || *status == reqwest::StatusCode::TOO_MANY_REQUESTS
            }
            Self::Io(e) => matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::ConnectionAborted
            ),
            _ => false,
        }
    }

    pub fn is_host_not_found(&self) -> bool {
        matches!(self, Self::Transport(e) if error_chain_matches(e, &is_unknown_host_error))
    }

    pub fn is_tls_failure(&self) -> bool {
        matches!(self, Self::Transport(e) if error_chain_matches(e, &is_tls_error_that_stays))
    }

    /// A proxy or lost connection can end a request while the server still has work to do. Gradient server errors always include a code.
    pub fn may_still_run_on_server(&self) -> bool {
        match self {
            Self::Transport(e) => !e.is_builder() && !e.is_connect(),
            Self::Api { status, .. } => {
                status.is_server_error() && self.server_error_code().is_none()
            }
            _ => false,
        }
    }
}

fn error_chain_matches(
    error: &(dyn Error + 'static),
    check: &dyn Fn(&(dyn Error + 'static)) -> bool,
) -> bool {
    check(error)
        || error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .is_some_and(|inner| error_chain_matches(inner, check))
        || error
            .source()
            .is_some_and(|source| error_chain_matches(source, check))
}

fn is_unknown_host_error(error: &(dyn Error + 'static)) -> bool {
    const WINDOWS_HOST_NOT_FOUND: i32 = 11001;
    const UNIX_MESSAGES: [&str; 5] = [
        "Name or service not known",
        "nodename nor servname provided",
        "Name does not resolve",
        "No address associated with hostname",
        "Name has no usable address",
    ];
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        let message = error.to_string();
        (cfg!(windows) && error.raw_os_error() == Some(WINDOWS_HOST_NOT_FOUND))
            || UNIX_MESSAGES.iter().any(|text| message.contains(text))
    })
}

fn is_tls_error_that_stays(error: &(dyn Error + 'static)) -> bool {
    matches!(
        error.downcast_ref(),
        Some(
            rustls::Error::InvalidCertificate(_)
                | rustls::Error::NoCertificatesPresented
                | rustls::Error::PeerIncompatible(_)
                | rustls::Error::InvalidMessage(_)
        )
    )
}

impl fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api {
                status,
                message,
                machine_readable_parts,
            } => {
                write!(f, "api error ({}): {}", status.as_u16(), message)?;
                let missing = &machine_readable_parts.missing_permissions;
                if missing.is_empty() {
                    return Ok(());
                }
                write!(
                    f,
                    " Missing permissions of this user or API key: {}.",
                    missing.join(", ")
                )
            }
            Self::Unauthorized(message) => write!(
                f,
                "unauthorized: {}",
                message.as_deref().unwrap_or("token missing or rejected")
            ),
            Self::WebBrowserSignInRequired => f.write_str(
                "This operation needs a session from sign-in on the web interface. The browser flow of `gradient login` can't sign in for this operation. API keys don't work either. Run the operation on the web interface, or sign in with `gradient login --username <USERNAME>` if the account has a password.",
            ),
            Self::Transport(e) => {
                write!(f, "transport error: {e}")?;
                let mut source = e.source();
                while let Some(error) = source {
                    write!(f, ": {error}")?;
                    source = error.source();
                }
                Ok(())
            }
            Self::Decode(e) => write!(f, "decode error: {}", e),
            Self::Io(e) => write!(f, "io error: {}", e),
            Self::InvalidTaskEvaluationOrBuildArgument(message) => f.write_str(message),
            Self::InvalidPathSegment(segment) => write!(f, "Cannot use `{segment}` as a name or UUID."),
            Self::UploadOutcomeUnknown { store_path } => write!(
                f,
                "Whether {store_path} uploaded successfully is unknown. The server response never arrived and the cache doesn't show a copy with the same content. Upload the path again."
            ),
        }
    }
}

impl Error for ConnectorError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Transport(e) => Some(e),
            Self::Decode(e) => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for ConnectorError {
    fn from(e: reqwest::Error) -> Self {
        Self::Transport(e)
    }
}

impl From<serde_json::Error> for ConnectorError {
    fn from(e: serde_json::Error) -> Self {
        Self::Decode(e)
    }
}

impl From<io::Error> for ConnectorError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_certificate_is_found_inside_an_io_error() {
        let refused = rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        let inside = io::Error::other(io::Error::other(refused));
        assert!(error_chain_matches(&inside, &is_tls_error_that_stays));

        for passing in [
            io::Error::other(rustls::Error::DecryptError),
            io::Error::from(io::ErrorKind::UnexpectedEof),
        ] {
            assert!(!error_chain_matches(&passing, &is_tls_error_that_stays));
        }
    }

    #[test]
    fn an_unknown_host_is_different_from_a_name_server_that_does_not_answer() {
        let lookup = |reason: &str| {
            let text = format!("failed to lookup address information: {reason}");
            error_chain_matches(&io::Error::other(text), &is_unknown_host_error)
        };
        assert!(lookup("Name or service not known"));
        assert!(lookup("Name has no usable address"));
        assert!(!lookup("Temporary failure in name resolution"));
    }
}
