/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_api_types::repository_login_removal::redact_credentials_in_text;

/// Join the error and its causes with `: `. Skip any cause whose text already appeared. Many wrappers, such as the IO errors of tungstenite, also print the source in their own message.
pub fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    for cause in std::iter::successors(Some(error), |e| e.source()) {
        let part = cause.to_string();
        if !parts.iter().any(|shown| shown.contains(&part)) {
            parts.push(part);
        }
    }
    parts.join(": ")
}

pub fn redact_and_truncate(error: &str) -> String {
    const MAX_BYTES: usize = 8 * 1024;
    let error = redact_credentials_in_text(error);
    match error.len() <= MAX_BYTES {
        true => error.into_owned(),
        false => format!(
            "{} [truncated]",
            &error[..error.floor_char_boundary(MAX_BYTES)]
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;

    #[derive(Debug)]
    struct Wrapped(String, Option<Box<Wrapped>>);

    impl fmt::Display for Wrapped {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl std::error::Error for Wrapped {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|e| e as _)
        }
    }

    fn wrapped(text: &str, source: Option<Wrapped>) -> Wrapped {
        Wrapped(text.into(), source.map(Box::new))
    }

    #[test]
    fn a_long_error_text_ends_at_a_character_boundary() {
        assert_eq!(redact_and_truncate("short"), "short");

        let truncated = redact_and_truncate(&"ü".repeat(8 * 1024));
        assert_eq!(truncated, format!("{} [truncated]", "ü".repeat(4 * 1024)));
    }

    #[test]
    fn a_login_at_the_cut_of_a_long_error_text_is_hidden() {
        let shown = "x".repeat(8 * 1024 - 20);
        let error = format!("{shown} https://me:SEC/RET@h/r failed");

        assert_eq!(
            redact_and_truncate(&error),
            format!("{shown} https://h/r failed")
        );
    }

    #[test]
    fn presigned_s3_url_signature_removed_at_truncation_limit() {
        let url = "https://s3.example.com/k?X-Amz-Credential=AKIAEXAMPLE&X-Amz-Signature=secret";
        for start in [0, 8 * 1024 - 40] {
            let text = format!("{} {url} {}", "x".repeat(start), "y".repeat(8 * 1024));
            let shown = redact_and_truncate(&text);
            assert!(shown.contains("https://s3.example.com/k "), "{shown}");
            assert!(shown.ends_with(" [truncated]"), "{shown}");
            assert!(!shown.contains("X-Amz"), "{shown}");
        }
    }

    #[test]
    fn joins_each_cause_under_its_context() {
        let error = wrapped(
            "deep GC unit nars/ql",
            Some(wrapped("listing failed", None)),
        );
        assert_eq!(error_chain(&error), "deep GC unit nars/ql: listing failed");
    }

    #[test]
    fn skips_a_cause_the_wrapper_already_printed() {
        let lookup = "failed to lookup address information: Name or service not known";
        let error = wrapped(
            "dial WebSocket wss://r3.invalid/proto",
            Some(wrapped(
                &format!("IO error: {lookup}"),
                Some(wrapped(lookup, None)),
            )),
        );
        assert_eq!(
            error_chain(&error),
            format!("dial WebSocket wss://r3.invalid/proto: IO error: {lookup}")
        );
    }
}
