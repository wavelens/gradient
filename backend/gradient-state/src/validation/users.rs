/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{EntityLookup, ErrorCollector};
use gradient_types::input::{validate_display_name, validate_email, validate_external_username};
use std::collections::HashSet;

pub(super) fn validate(lookup: &EntityLookup, errors: &mut ErrorCollector) {
    let mut seen_lowercased_declared_usernames: HashSet<String> = HashSet::new();
    let mut seen_lowercase_declared_emails: HashSet<String> = HashSet::new();
    let mut seen_existing_account_ids: HashSet<uuid::Uuid> = HashSet::new();
    let mut seen_sign_in_identities = HashSet::new();
    for user in lookup.config.users.values() {
        let field = |key: &str| format!("users.{}.{key}", user.username);
        errors.record_input_error_at_field(
            field("username"),
            validate_external_username(&user.username),
        );
        errors.record_input_error_at_field(field("name"), validate_display_name(&user.name));
        errors.record_input_error_at_field(field("email"), validate_email(&user.email));

        if !seen_lowercased_declared_usernames.insert(user.username.to_lowercase()) {
            errors.push(
                field("username"),
                format!(
                    "Duplicate username '{}' (username comparison is case-insensitive)",
                    user.username
                ),
            );
        }
        if let Some(id) = &user.existing_account_id {
            match id.trim().parse::<uuid::Uuid>() {
                Ok(parsed) if !seen_existing_account_ids.insert(parsed) => errors.push(
                    field("existing_account_id"),
                    format!("existing_account_id '{id}' already in use by another declared user"),
                ),
                Ok(_) => {}
                Err(_) => errors.push(field("existing_account_id"), format!("Invalid UUID '{id}'")),
            }
        }
        let mut issuers = HashSet::new();
        for (at, identity) in user.sign_in_identities.iter().enumerate() {
            let field = field(&format!("sign_in_identities.{at}"));
            if identity.issuer.is_empty() || identity.subject.is_empty() {
                errors.push(field, "The fields issuer and subject must not be empty");
            } else if !issuers.insert(&identity.issuer) {
                errors.push(
                    field,
                    "This user already has an identity of the same issuer",
                );
            } else if !seen_sign_in_identities.insert(identity) {
                errors.push(field, "Another declared user already has this identity");
            }
        }
        if !seen_lowercase_declared_emails.insert(user.email.to_lowercase()) {
            errors.push(
                field("email"),
                format!(
                    "Another declared user already used the email address '{}'",
                    user.email
                ),
            );
        }
    }
}
