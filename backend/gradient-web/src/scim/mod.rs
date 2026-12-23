/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod discovery;
mod dto;
mod error;
mod filter;
pub mod groups;
pub mod users;

pub use error::{ScimError, ScimErrorBody, ScimResult};

fn build_scim_account_access(
    state: &gradient_core::ServerState,
) -> gradient_db::users::ScimAccountAccess {
    let methods = state.login_methods();
    gradient_db::users::ScimAccountAccess {
        unmanaged_sign_in_issuers: methods.oidc.then(|| {
            methods
                .providers
                .iter()
                .map(|provider| provider.issuer().to_owned())
                .collect()
        }),
    }
}
