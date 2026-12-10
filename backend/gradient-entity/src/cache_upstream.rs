/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::project_cache::CacheSubscriptionMode;
use crate::ids::{CacheId, CacheUpstreamId};
use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(
    Debug, Clone, Default, PartialEq, Eq, DeriveActiveEnum, EnumIter, Deserialize, Serialize,
)]
#[sea_orm(rs_type = "i32", db_type = "Integer")]
pub enum CacheUpstreamKind {
    #[sea_orm(num_value = 0)]
    Internal,
    #[sea_orm(num_value = 1)]
    GradientProto,
    #[default]
    #[sea_orm(num_value = 2)]
    Http,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, DeriveActiveEnum, EnumIter, Deserialize, Serialize)]
#[sea_orm(rs_type = "i32", db_type = "Integer")]
pub enum UpstreamCredentialScheme {
    #[sea_orm(num_value = 0)]
    Bearer,
    #[sea_orm(num_value = 1)]
    Basic,
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "cache_upstream")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: CacheUpstreamId,
    pub cache: CacheId,
    pub display_name: String,
    pub mode: CacheSubscriptionMode,
    pub kind: CacheUpstreamKind,
    pub upstream_cache: Option<CacheId>,
    pub url: Option<String>,
    pub public_key: Option<String>,
    pub remote_cache_name: Option<String>,
    #[serde(skip_serializing)]
    pub encrypted_credential: Option<String>,
    pub credential_scheme: Option<UpstreamCredentialScheme>,
    pub http1_only: bool,
    pub never_copy_to_cache: bool,
    pub active: bool,
    pub want_mass_query: bool,
    pub nix_cache_info_fetched_at: Option<NaiveDateTime>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            id: Default::default(),
            cache: Default::default(),
            display_name: Default::default(),
            mode: Default::default(),
            kind: Default::default(),
            upstream_cache: None,
            url: None,
            public_key: None,
            remote_cache_name: None,
            encrypted_credential: None,
            credential_scheme: None,
            http1_only: false,
            never_copy_to_cache: false,
            active: true,
            want_mass_query: false,
            nix_cache_info_fetched_at: None,
        }
    }
}

#[derive(Copy, Clone, Debug, EnumIter)]
pub enum Relation {
    Cache,
}

impl RelationTrait for Relation {
    fn def(&self) -> RelationDef {
        match self {
            Self::Cache => Entity::belongs_to(super::cache::Entity)
                .from(Column::Cache)
                .to(super::cache::Column::Id)
                .into(),
        }
    }
}

impl ActiveModelBehavior for ActiveModel {}

#[derive(Debug, Clone, PartialEq)]
pub enum CacheUpstreamSource<'a> {
    Internal {
        cache_id: CacheId,
    },
    GradientProto {
        url: &'a str,
        remote_cache: &'a str,
        public_key: Option<&'a str>,
    },
    Http {
        url: &'a str,
        public_key: &'a str,
    },
}

impl Model {
    pub fn as_source(&self) -> Option<CacheUpstreamSource<'_>> {
        match self.kind {
            CacheUpstreamKind::Internal => self
                .upstream_cache
                .map(|cache_id| CacheUpstreamSource::Internal { cache_id }),
            CacheUpstreamKind::GradientProto => Some(CacheUpstreamSource::GradientProto {
                url: self.url.as_deref()?,
                remote_cache: self.remote_cache_name.as_deref()?,
                public_key: self.public_key.as_deref(),
            }),
            CacheUpstreamKind::Http => Some(CacheUpstreamSource::Http {
                url: self.url.as_deref()?,
                public_key: self.public_key.as_deref()?,
            }),
        }
    }
}

impl From<UpstreamCredentialScheme> for gradient_api_types::CredentialSchemeItem {
    fn from(scheme: UpstreamCredentialScheme) -> Self {
        match scheme {
            UpstreamCredentialScheme::Basic => Self::Basic,
            UpstreamCredentialScheme::Bearer => Self::Bearer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{CacheId, CacheUpstreamId};

    fn base() -> Model {
        Model {
            id: CacheUpstreamId::nil(),
            cache: CacheId::nil(),
            display_name: "x".into(),
            mode: CacheSubscriptionMode::ReadOnly,
            kind: CacheUpstreamKind::Http,
            upstream_cache: None,
            url: None,
            public_key: None,
            remote_cache_name: None,
            encrypted_credential: None,
            credential_scheme: None,
            http1_only: false,
            never_copy_to_cache: false,
            active: true,
            want_mass_query: false,
            nix_cache_info_fetched_at: None,
        }
    }

    #[test]
    fn as_source_internal() {
        let id = CacheId::now_v7();
        let m = Model {
            kind: CacheUpstreamKind::Internal,
            upstream_cache: Some(id),
            ..base()
        };
        assert_eq!(
            m.as_source(),
            Some(CacheUpstreamSource::Internal { cache_id: id })
        );
    }

    #[test]
    fn as_source_gradient_proto() {
        let m = Model {
            kind: CacheUpstreamKind::GradientProto,
            url: Some("https://remote.example".into()),
            remote_cache_name: Some("prod".into()),
            public_key: Some("k:abc".into()),
            ..base()
        };
        assert_eq!(
            m.as_source(),
            Some(CacheUpstreamSource::GradientProto {
                url: "https://remote.example",
                remote_cache: "prod",
                public_key: Some("k:abc"),
            })
        );
    }

    #[test]
    fn as_source_http() {
        let m = Model {
            kind: CacheUpstreamKind::Http,
            url: Some("https://cache.nixos.org".into()),
            public_key: Some("cache.nixos.org-1:abc".into()),
            ..base()
        };
        assert_eq!(
            m.as_source(),
            Some(CacheUpstreamSource::Http {
                url: "https://cache.nixos.org",
                public_key: "cache.nixos.org-1:abc",
            })
        );
    }

    #[test]
    fn serialize_cache_upstream_model_omits_encrypted_credential() {
        let m = Model {
            encrypted_credential: Some("c2VjcmV0LWNpcGhlcnRleHQ=".into()),
            credential_scheme: Some(UpstreamCredentialScheme::Basic),
            ..base()
        };
        let json = serde_json::to_string(&m).unwrap();
        assert!(!json.contains("encrypted_credential"));
        assert!(!json.contains("c2VjcmV0LWNpcGhlcnRleHQ="));
        assert!(json.contains(r#""credential_scheme":"Basic""#));
    }

    #[test]
    fn as_source_inconsistent_returns_none() {
        let m = Model {
            kind: CacheUpstreamKind::Http,
            url: None,
            public_key: None,
            ..base()
        };
        assert!(m.as_source().is_none());
    }
}
