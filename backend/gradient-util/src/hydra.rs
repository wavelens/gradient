/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

/// Lines have the format `<type> <subtype> <path> [<defaultpath>]`. The optional fourth field is
/// ignored.
pub fn parse_hydra_product_line(line: &str) -> Option<(String, String, String)> {
    let mut parts = line.split_whitespace();
    let file_type = parts.next()?.to_string();
    let subtype = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    if [&file_type, &subtype, &path]
        .into_iter()
        .any(|field| field.contains(char::is_control))
    {
        return None;
    }
    Some((file_type, subtype, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_file_type() {
        assert_eq!(
            parse_hydra_product_line("file binary-dist /nix/store/xyz/foo.tar.gz"),
            Some((
                "file".into(),
                "binary-dist".into(),
                "/nix/store/xyz/foo.tar.gz".into()
            )),
        );
    }

    #[test]
    fn parse_doc_type() {
        assert_eq!(
            parse_hydra_product_line("doc readme /nix/store/xyz/README.md"),
            Some((
                "doc".into(),
                "readme".into(),
                "/nix/store/xyz/README.md".into()
            )),
        );
    }

    #[test]
    fn parse_nix_build_type() {
        assert_eq!(
            parse_hydra_product_line("nix-build out /nix/store/xyz"),
            Some(("nix-build".into(), "out".into(), "/nix/store/xyz".into())),
        );
    }

    #[test]
    fn parse_report_with_defaultpath_drops_extra() {
        assert_eq!(
            parse_hydra_product_line("report coverage /nix/store/xyz/cov index.html"),
            Some((
                "report".into(),
                "coverage".into(),
                "/nix/store/xyz/cov".into()
            )),
        );
    }

    #[test]
    fn parse_rejects_too_few_tokens() {
        assert_eq!(parse_hydra_product_line("file binary-dist"), None);
        assert_eq!(parse_hydra_product_line("file"), None);
        assert_eq!(parse_hydra_product_line(""), None);
    }

    #[test]
    fn a_nul_byte_in_a_field_drops_the_line() {
        assert_eq!(
            parse_hydra_product_line("file doc\0 /nix/store/xyz/a"),
            None
        );
        assert!(parse_hydra_product_line("file\tdoc\t/nix/store/xyz/a").is_some());
    }
}
