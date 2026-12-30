/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::Cli;
use super::cli::{
    BuildArgs, CacheArgs, DatabaseArgs, EvalArgs, ExecArgs, GcArgs, GitHubTokenArgs,
    GradientCiArgs, HttpArgs, LogArgs, MetricsArgs, NarArgs, NarStoreKind, OutboundConnectionArgs,
    PermissionsArgs, ProtoArgs, PullRequestsArgs, RegistrationArgs, SbomArgs, SchedulerArgs,
    SecretsArgs, SentryArgs, ServerArgs, SshArgs, StateArgs, TrustArgs, UploadArgs,
};
use ipnet::IpNet;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub struct OidcConfig {
    pub client_id: String,
    pub client_secret_file: String,
    pub scopes: Vec<String>,
    pub discovery_url: String,
    pub required: bool,
}

#[derive(Debug, Clone)]
pub struct ScimConfig {
    pub token_file: String,
    pub hard_delete: bool,
}

#[derive(Debug, Clone)]
pub struct EmailConfig {
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_username: String,
    pub smtp_password_file: String,
    pub from_address: String,
    pub from_name: String,
    pub enable_tls: bool,
    pub require_verification: bool,
    pub unregistered_recipient_domains: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GitHubAppConfig {
    pub app_id: u64,
    pub private_key_file: String,
    pub webhook_secret_file: String,
}

#[derive(Debug, Clone)]
pub struct GiteaOAuthConfig {
    pub instance_base_url: String,
    pub git_host_type: crate::GitHostType,
    pub client_id: String,
    pub client_secret_file: String,
}

#[derive(Debug, Clone)]
pub struct MetricsConfig {
    pub token: String,
}

#[derive(Debug, Clone, Default)]
pub struct NetworkConfig {
    pub trusted_proxies: Vec<IpNet>,
    pub local_ips: Vec<IpNet>,
}

#[derive(Debug, Clone)]
pub struct S3Config {
    pub bucket: String,
    pub region: String,
    pub endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key_file: Option<String>,
    pub prefix: String,
    /// The `false` default is requesting path-style URLs. MinIO, Garage and most self-hosted
    /// backends are requiring path-style. AWS direct is ignoring this flag.
    pub virtual_hosted_style: bool,
    pub redirect_to_signed_url: bool,
    pub no_progress_timeout: std::time::Duration,
    pub max_retries: usize,
    pub retry_timeout: std::time::Duration,
}

const GC_ROOTS_DIRECTORY: &str = "/nix/var/nix/gcroots";
const NIX_STORE_DIR: &str = "/nix/store";

#[derive(Debug, Clone)]
pub struct NixStoreConfig {
    pub daemon_socket: PathBuf,
    pub gcroots_dir: PathBuf,
    pub nar_zstd_level: i32,
    pub daemon_max_connections: usize,
    pub store_dir: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum StorageSettingsError {
    #[error(
        "A value exists for `s3.bucket`, but `storage.backend` isn't `\"s3\"`. Set `storage.backend = \"s3\"` to store NAR files in S3, or remove `s3.bucket`."
    )]
    S3BucketWithoutS3Kind,
    #[error("`storage.backend` is `\"s3\"`, but `s3.bucket` has no value.")]
    S3KindWithoutBucket,
    #[error(
        "`nixStore.gcrootsDir` is `{0}` and must be inside `/nix/var/nix/gcroots/`. The Nix garbage collector ignores roots outside that directory."
    )]
    GcRootsOutsideCollectorTree(String),
    #[error(
        "`storage.backend = \"nix-store\"` can't run with `trust.isolateProjects`. All projects share the Nix store on the server host. Set `storage.backend` to `\"file\"` or `\"s3\"`, or turn off `trust.isolateProjects`."
    )]
    HostStoreAsNarWithIsolation,
}

impl Cli {
    pub fn nar_store_kind(&self) -> NarStoreKind {
        self.storage.backend
    }

    pub fn validate_storage(&self) -> Result<(), StorageSettingsError> {
        match (self.nar_store_kind(), self.s3.bucket.is_some()) {
            (NarStoreKind::S3, false) => Err(StorageSettingsError::S3KindWithoutBucket),
            (NarStoreKind::File | NarStoreKind::NixStore, true) => {
                Err(StorageSettingsError::S3BucketWithoutS3Kind)
            }
            (NarStoreKind::NixStore, false) if self.trust.isolate_projects => {
                Err(StorageSettingsError::HostStoreAsNarWithIsolation)
            }
            (NarStoreKind::NixStore, false) => {
                let gcroots_dir = &self.nix_store.gcroots_dir;
                let inside_collector_tree = gcroots_dir.starts_with(GC_ROOTS_DIRECTORY)
                    && gcroots_dir != Path::new(GC_ROOTS_DIRECTORY)
                    && gcroots_dir
                        .components()
                        .all(|component| component != Component::ParentDir);
                if inside_collector_tree {
                    Ok(())
                } else {
                    Err(StorageSettingsError::GcRootsOutsideCollectorTree(
                        gcroots_dir.display().to_string(),
                    ))
                }
            }
            (NarStoreKind::File, false) | (NarStoreKind::S3, true) => Ok(()),
        }
    }

    pub fn nix_store_config(&self) -> Option<NixStoreConfig> {
        (self.nar_store_kind() == NarStoreKind::NixStore).then(|| NixStoreConfig {
            daemon_socket: self.nix_store.daemon_socket.clone(),
            gcroots_dir: self.nix_store.gcroots_dir.clone(),
            nar_zstd_level: self.nix_store.nar_zstd_level,
            daemon_max_connections: self.nix_store.daemon_max_connections,
            store_dir: PathBuf::from(NIX_STORE_DIR),
        })
    }

    pub fn oidc_config(&self) -> Result<Option<OidcConfig>, ConfigError> {
        if !self.oidc.enable {
            return Ok(None);
        }
        let required = |value, setting| required_setting("GRADIENT_OIDC_ENABLE", value, setting);
        Ok(Some(OidcConfig {
            client_id: required(&self.oidc.client_id, "GRADIENT_OIDC_CLIENT_ID")?,
            client_secret_file: required(
                &self.oidc.client_secret_file,
                "GRADIENT_OIDC_CLIENT_SECRET_FILE",
            )?,
            scopes: self.oidc.scopes.clone(),
            discovery_url: required(&self.oidc.discovery_url, "GRADIENT_OIDC_DISCOVERY_URL")?,
            required: self.oidc.required,
        }))
    }

    pub fn scim_config(&self) -> Result<Option<ScimConfig>, ConfigError> {
        if !self.scim.enable {
            return Ok(None);
        }
        Ok(Some(ScimConfig {
            token_file: required_setting(
                "GRADIENT_SCIM_ENABLE",
                &self.scim.token_file,
                "GRADIENT_SCIM_TOKEN_FILE",
            )?,
            hard_delete: self.scim.hard_delete,
        }))
    }

    pub fn email_config(&self) -> Result<Option<EmailConfig>, ConfigError> {
        if !self.email.enable {
            return Ok(None);
        }
        let required = |value, setting| required_setting("GRADIENT_EMAIL_ENABLE", value, setting);
        Ok(Some(EmailConfig {
            smtp_host: required(&self.email.smtp_host, "GRADIENT_EMAIL_SMTP_HOST")?,
            smtp_port: self.email.smtp_port,
            smtp_username: required(&self.email.smtp_username, "GRADIENT_EMAIL_SMTP_USERNAME")?,
            smtp_password_file: required(
                &self.email.smtp_password_file,
                "GRADIENT_EMAIL_SMTP_PASSWORD_FILE",
            )?,
            from_address: required(&self.email.from_address, "GRADIENT_EMAIL_FROM_ADDRESS")?,
            from_name: self.email.from_name.clone(),
            enable_tls: self.email.smtp_use_tls,
            require_verification: self.email.require_verification,
            unregistered_recipient_domains: self.email.unregistered_recipient_domains.clone(),
        }))
    }

    pub fn github_app_config(&self) -> Option<GitHubAppConfig> {
        Some(GitHubAppConfig {
            app_id: self.github_app.id?.get(),
            private_key_file: self.github_app.private_key_file.clone()?,
            webhook_secret_file: self.github_app.webhook_secret_file.clone()?,
        })
    }

    pub fn gitea_app_config(&self) -> Option<GiteaOAuthConfig> {
        Some(GiteaOAuthConfig {
            instance_base_url: self
                .gitea_app
                .instance_base_url
                .as_deref()?
                .trim_end_matches('/')
                .to_owned(),
            git_host_type: self.gitea_app.git_host_type.into(),
            client_id: self.gitea_app.client_id.clone()?,
            client_secret_file: self.gitea_app.client_secret_file.clone()?,
        })
    }

    pub fn s3_config(&self) -> Option<S3Config> {
        if self.nar_store_kind() != NarStoreKind::S3 {
            return None;
        }
        self.s3.bucket.as_ref().map(|bucket| S3Config {
            bucket: bucket.clone(),
            region: self.s3.region.clone(),
            endpoint: self.s3.endpoint.clone(),
            access_key_id: self.s3.access_key_id.clone(),
            secret_access_key_file: self.s3.secret_access_key_file.clone(),
            prefix: self.s3.prefix.clone(),
            virtual_hosted_style: self.s3.virtual_hosted_style,
            redirect_to_signed_url: self.s3.redirect_to_signed_url,
            no_progress_timeout: std::time::Duration::from_secs(self.s3.read_timeout_secs),
            max_retries: self.s3.max_retries,
            retry_timeout: std::time::Duration::from_secs(self.s3.retry_timeout_secs),
        })
    }

    pub fn network_config(&self) -> Result<NetworkConfig, ConfigError> {
        Ok(NetworkConfig {
            trusted_proxies: super::cli::parse_cidr_list(&self.http.trusted_proxies)
                .map_err(ConfigError::TrustedProxies)?,
            local_ips: super::cli::parse_cidr_list(&self.http.local_ips)
                .map_err(ConfigError::LocalIps)?,
        })
    }

    pub fn metrics_config(&self) -> Option<MetricsConfig> {
        let path = self.metrics.token_file.as_ref()?;
        let raw = std::fs::read_to_string(path).ok()?;
        let token = raw.trim().to_string();
        if token.is_empty() {
            return None;
        }
        Some(MetricsConfig { token })
    }
}

fn required_setting(
    feature: &'static str,
    value: &Option<String>,
    setting: &'static str,
) -> Result<String, ConfigError> {
    value
        .clone()
        .ok_or(ConfigError::MissingFeatureSetting { setting, feature })
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{setting} has no value. {feature} needs this setting.")]
    MissingFeatureSetting {
        setting: &'static str,
        feature: &'static str,
    },
    #[error("GRADIENT_HTTP_TRUSTED_PROXIES: {0}")]
    TrustedProxies(#[source] super::cli::CidrParseError),
    #[error("GRADIENT_HTTP_LOCAL_IPS: {0}")]
    LocalIps(#[source] super::cli::CidrParseError),
}

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub log: LogArgs,
    pub server: ServerArgs,
    pub secrets: SecretsArgs,
    pub state: StateArgs,
    pub permissions: PermissionsArgs,
    pub registration: RegistrationArgs,
    pub sbom: SbomArgs,
    pub trust: TrustArgs,
    pub gradient_ci: GradientCiArgs,
    pub ssh: SshArgs,
    pub sentry: SentryArgs,
    pub pull_requests: PullRequestsArgs,
    pub database: DatabaseArgs,
    pub http: HttpArgs,
    pub proto: ProtoArgs,
    pub outbound: OutboundConnectionArgs,
    pub upload: UploadArgs,
    pub nar: NarArgs,
    pub cache: CacheArgs,
    pub gc: GcArgs,
    pub eval: EvalArgs,
    pub build: BuildArgs,
    pub scheduler: SchedulerArgs,
    pub exec: ExecArgs,
    pub oidc: Option<OidcConfig>,
    pub scim: Option<ScimConfig>,
    pub email: Option<EmailConfig>,
    pub s3: Option<S3Config>,
    pub github_app: Option<GitHubAppConfig>,
    pub github: GitHubTokenArgs,
    pub gitea_app: Option<GiteaOAuthConfig>,
    pub metrics: Option<MetricsConfig>,
    /// These pipeline settings are always present. The `metrics` field is gating only the
    /// scrape token.
    pub metrics_args: MetricsArgs,
    pub network: NetworkConfig,
    pub nar_store_kind: NarStoreKind,
    pub effective_options: Vec<super::cli::EffectiveConfigOption>,
}

impl RuntimeConfig {
    pub fn from_cli(cli: &Cli) -> Result<Self, ConfigError> {
        Ok(Self {
            log: cli.log.clone(),
            server: cli.server.clone(),
            secrets: cli.secrets.clone(),
            state: cli.state.clone(),
            permissions: cli.permissions.clone(),
            registration: cli.registration.clone(),
            sbom: cli.sbom.clone(),
            trust: cli.trust.clone(),
            gradient_ci: cli.gradient_ci.clone(),
            ssh: cli.ssh.clone(),
            sentry: cli.sentry.clone(),
            pull_requests: cli.pull_requests.clone(),
            database: cli.database.clone(),
            http: cli.http.clone(),
            proto: cli.proto.clone(),
            outbound: cli.outbound.clone(),
            upload: cli.upload.clone(),
            nar: cli.nar.clone(),
            cache: cli.cache.clone(),
            gc: cli.gc.clone(),
            eval: cli.eval.clone(),
            build: cli.build.clone(),
            scheduler: cli.scheduler.clone(),
            exec: cli.exec.clone(),
            oidc: cli.oidc_config()?,
            scim: cli.scim_config()?,
            email: cli.email_config()?,
            s3: cli.s3_config(),
            github_app: cli.github_app_config(),
            github: cli.github.clone(),
            gitea_app: cli.gitea_app_config(),
            metrics: cli.metrics_config(),
            metrics_args: cli.metrics.clone(),
            network: cli.network_config()?,
            nar_store_kind: cli.nar_store_kind(),
            effective_options: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn base_cli() -> Cli {
        use crate::cli::*;
        Cli {
            log: LogArgs {
                level_default: "error".into(),
                ..Default::default()
            },
            server: ServerArgs {
                serve_url: "http://127.0.0.1:3000".into(),
                use_tls: false,
                base_dir: "/tmp/gradient-test".into(),
                ..Default::default()
            },
            secrets: SecretsArgs {
                crypt_file: "test-secret".into(),
                old_crypt_file: None,
                jwt_file: "test-jwt".into(),
            },
            registration: RegistrationArgs { enable: false },
            proto: ProtoArgs {
                max_connections: std::num::NonZeroUsize::new(16).expect("non-zero"),
                discoverable: false,
                ..Default::default()
            },
            email: EmailArgs {
                from_name: "Gradient Test".into(),
                smtp_use_tls: false,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn oidc_config_requires_enable_and_all_fields() {
        assert!(base_cli().oidc_config().unwrap().is_none());

        let mut cli = base_cli();
        cli.oidc.enable = true;
        assert_eq!(
            cli.oidc_config().expect_err("refused").to_string(),
            "GRADIENT_OIDC_CLIENT_ID has no value. GRADIENT_OIDC_ENABLE needs this setting."
        );

        cli.oidc.client_id = Some("client-id".into());
        cli.oidc.client_secret_file = Some("/run/secrets/oidc".into());
        cli.oidc.discovery_url = Some("https://idp.example.com".into());
        assert_eq!(
            cli.oidc_config().unwrap().expect("configured").client_id,
            "client-id"
        );
    }

    #[test]
    fn email_config_requires_enable_and_smtp_details() {
        assert!(base_cli().email_config().unwrap().is_none());

        let mut cli = base_cli();
        cli.email.enable = true;
        assert!(cli.email_config().is_err(), "enabled without an smtp host");

        cli.email.smtp_host = Some("smtp.example.com".into());
        cli.email.smtp_username = Some("user".into());
        cli.email.smtp_password_file = Some("/run/secrets/smtp".into());
        cli.email.from_address = Some("gradient@example.com".into());
        let config = cli.email_config().unwrap().expect("configured");
        assert_eq!(config.smtp_host, "smtp.example.com");
        assert_eq!(config.smtp_port, 587);
    }

    #[test]
    fn github_app_config_requires_all_three_fields() {
        assert!(base_cli().github_app_config().is_none());

        let mut cli = base_cli();
        cli.github_app.id = std::num::NonZeroU64::new(42);
        assert!(cli.github_app_config().is_none(), "id alone is not enough");

        cli.github_app.id = std::num::NonZeroU64::new(12345);
        cli.github_app.private_key_file = Some("/run/secrets/github-app.pem".into());
        cli.github_app.webhook_secret_file = Some("/run/secrets/github-webhook".into());
        let config = cli.github_app_config().expect("configured");
        assert_eq!(config.app_id, 12345);
        assert_eq!(config.private_key_file, "/run/secrets/github-app.pem");
        assert_eq!(config.webhook_secret_file, "/run/secrets/github-webhook");
    }

    #[test]
    fn s3_config_needs_s3_kind_and_a_bucket_and_fills_defaults() {
        assert!(base_cli().s3_config().is_none());

        let mut cli = base_cli();
        cli.s3.bucket = Some("my-bucket".into());
        assert!(cli.s3_config().is_none(), "bucket without the s3 kind");

        cli.storage.backend = NarStoreKind::S3;
        let config = cli.s3_config().expect("configured");
        assert_eq!(config.bucket, "my-bucket");
        assert_eq!(config.region, "us-east-1");
        assert!(config.endpoint.is_none());
    }

    mod storage {
        use super::*;

        #[test]
        fn refuses_s3_bucket_with_file_kind() {
            let mut cli = base_cli();
            cli.s3.bucket = Some("b".into());
            assert_eq!(cli.nar_store_kind(), NarStoreKind::File);
            let error = cli.validate_storage().unwrap_err();
            assert!(
                matches!(error, StorageSettingsError::S3BucketWithoutS3Kind),
                "{error}"
            );
            assert!(
                error.to_string().contains(r#"storage.backend = "s3""#),
                "{error}"
            );
        }

        #[test]
        fn refuses_s3_kind_without_bucket() {
            let mut cli = base_cli();
            cli.storage.backend = NarStoreKind::S3;
            assert!(matches!(
                cli.validate_storage(),
                Err(StorageSettingsError::S3KindWithoutBucket)
            ));

            cli.s3.bucket = Some("b".into());
            assert!(cli.validate_storage().is_ok());
        }

        #[test]
        fn refuses_the_host_nix_store_with_isolated_projects() {
            let mut cli = base_cli();
            cli.trust.isolate_projects = true;
            assert!(cli.validate_storage().is_ok());

            cli.storage.backend = NarStoreKind::NixStore;
            assert!(matches!(
                cli.validate_storage(),
                Err(StorageSettingsError::HostStoreAsNarWithIsolation)
            ));
        }

        #[test]
        fn refuses_gcroots_outside_gcroots_tree() {
            let mut cli = base_cli();
            cli.storage.backend = NarStoreKind::NixStore;
            assert!(cli.validate_storage().is_ok(), "the default gcroots dir");

            for outside in [
                "/var/lib/x",
                "/nix/var/nix/gcroots",
                "/nix/var/nix/gcroots/../x",
            ] {
                cli.nix_store.gcroots_dir = outside.into();
                assert!(
                    matches!(
                        cli.validate_storage(),
                        Err(StorageSettingsError::GcRootsOutsideCollectorTree(_))
                    ),
                    "{outside}"
                );
            }
        }

        #[test]
        fn nix_store_config_only_for_nix_store_kind() {
            let mut cli = base_cli();
            assert!(cli.nix_store_config().is_none());

            cli.storage.backend = NarStoreKind::NixStore;
            let config = cli.nix_store_config().expect("configured");
            assert_eq!(config.nar_zstd_level, 1);
            assert_eq!(config.daemon_max_connections, 8);
            assert_eq!(config.store_dir, std::path::Path::new("/nix/store"));
            assert_eq!(
                config.daemon_socket,
                std::path::Path::new("/nix/var/nix/daemon-socket/socket")
            );
        }

        #[test]
        fn refuses_zstd_level_out_of_range() {
            use crate::cli::{NixStoreArgs, StorageKindArgs};
            use clap::{Args, FromArgMatches};
            let command = StorageKindArgs::augment_args(NixStoreArgs::augment_args(
                clap::Command::new("gradient-server"),
            ))
            .mut_args(|arg| arg.env(None));
            let parse = |level: &str| {
                command.clone().try_get_matches_from([
                    "gradient-server",
                    "--storage-backend",
                    "nix-store",
                    "--nix-store-nar-zstd-level",
                    level,
                ])
            };
            assert!(parse("10").is_err());
            assert!(parse("-8").is_err());
            let matches = parse("-7").expect("in range");
            let storage = StorageKindArgs::from_arg_matches(&matches).expect("parsed");
            let nix_store = NixStoreArgs::from_arg_matches(&matches).expect("parsed");
            assert_eq!(storage.backend, NarStoreKind::NixStore);
            assert_eq!(nix_store.nar_zstd_level, -7);
        }

        #[test]
        fn kind_displays_as_its_flag_value() {
            assert_eq!(NarStoreKind::File.to_string(), "file");
            assert_eq!(NarStoreKind::S3.to_string(), "s3");
            assert_eq!(NarStoreKind::NixStore.to_string(), "nix-store");
        }
    }

    #[test]
    fn network_config_parses_cidrs_and_names_the_failing_list() {
        let cfg = base_cli()
            .network_config()
            .expect("default CIDR lists parse");
        assert!(!cfg.trusted_proxies.is_empty());
        assert!(!cfg.local_ips.is_empty());

        let mut cli = base_cli();
        cli.http.trusted_proxies = vec!["not-a-cidr".into()];
        assert!(
            cli.network_config()
                .unwrap_err()
                .to_string()
                .contains("GRADIENT_HTTP_TRUSTED_PROXIES")
        );

        let mut cli = base_cli();
        cli.http.local_ips = vec!["10.0.0.0/8".into(), "banana".into()];
        let err = cli.network_config().unwrap_err().to_string();
        assert!(err.contains("GRADIENT_HTTP_LOCAL_IPS"), "{err}");
        assert!(err.contains("banana"), "{err}");
    }

    #[test]
    fn metrics_config_reads_only_a_non_blank_token_file() {
        assert!(base_cli().metrics_config().is_none());

        let mut blank = tempfile::NamedTempFile::new().expect("tempfile");
        write!(blank, "   \n  ").expect("write");
        let mut cli = base_cli();
        cli.metrics.token_file = Some(blank.path().to_string_lossy().into_owned());
        assert!(cli.metrics_config().is_none(), "blank file is no config");

        let mut filled = tempfile::NamedTempFile::new().expect("tempfile");
        writeln!(filled, "  s3cret-token").expect("write");
        cli.metrics.token_file = Some(filled.path().to_string_lossy().into_owned());
        assert_eq!(cli.metrics_config().expect("Some").token, "s3cret-token");
    }

    #[test]
    fn scim_config_requires_enable_and_a_token_file() {
        assert!(base_cli().scim_config().unwrap().is_none());

        let mut cli = base_cli();
        cli.scim.enable = true;
        assert!(cli.scim_config().is_err(), "enabled without a token file");

        cli.scim.token_file = Some("/run/secrets/scim".into());
        cli.scim.hard_delete = true;
        let cfg = cli.scim_config().unwrap().expect("configured");
        assert_eq!(cfg.token_file, "/run/secrets/scim");
        assert!(cfg.hard_delete);
    }
}
