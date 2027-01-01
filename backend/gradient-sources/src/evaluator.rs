/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use async_trait::async_trait;
use gradient_wire::types::{
    DependencyDescriptionQuery, DerivationMetaReport, ExecSpec, License,
    NixEvaluationFetchUrlAccess,
};

pub type ResolvedDerivation = (String, Result<Resolved>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub drv_path: String,
    pub licenses: Vec<License>,
    pub exec: Option<ExecSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AttrError {
    pub attr: String,
    pub message: String,
}

pub type FoundDerivations<'a> = &'a (dyn Fn(Vec<ResolvedDerivation>) + Send + Sync);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShardSpec {
    pub pattern: String,
    pub only: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlakeEvalTarget {
    pub repository: String,
    pub input_overrides: Vec<(String, String)>,
    pub nix_evaluation_fetch_url_access: NixEvaluationFetchUrlAccess,
}

#[derive(Debug, Default)]
pub struct FlakeDiscovery {
    pub warnings: Vec<String>,
    pub errors: Vec<AttrError>,
    pub deferred: Vec<ShardSpec>,
}

#[async_trait]
pub trait EvalDependencies: Send + Sync {
    async fn build_imports(
        &self,
        derived_paths: Vec<String>,
        attribute_path: Vec<String>,
    ) -> Result<(), String>;

    async fn fetch_input(&self, request: String) -> Result<String, String>;
}

pub struct RefuseDependencies(pub &'static str);

#[async_trait]
impl EvalDependencies for RefuseDependencies {
    async fn build_imports(&self, _: Vec<String>, _: Vec<String>) -> Result<(), String> {
        Err(format!(
            "import from derivation is not available during {}",
            self.0
        ))
    }

    async fn fetch_input(&self, _request: String) -> Result<String, String> {
        Err(format!(
            "fetching inputs is not available during {}",
            self.0
        ))
    }
}

/// Production impls must run inside `tokio::task::spawn_blocking`. The embedded Nix C API with
/// Boehm GC cannot run on signal-blocked Tokio workers.
#[async_trait]
pub trait DerivationResolver: Send + Sync + std::fmt::Debug + 'static {
    async fn list_flake_derivations(
        &self,
        eval_target: &FlakeEvalTarget,
        wildcards: Vec<String>,
        run_overrides: Option<&str>,
        dependencies: &dyn EvalDependencies,
        found: FoundDerivations<'_>,
    ) -> Result<FlakeDiscovery>;

    async fn plan_shards(
        &self,
        _eval_target: &FlakeEvalTarget,
        _wildcards: Vec<String>,
        _dependencies: &dyn EvalDependencies,
    ) -> Result<(Vec<ShardSpec>, Vec<AttrError>)> {
        anyhow::bail!("this resolver cannot plan shards")
    }

    async fn list_given_shards(
        &self,
        _eval_target: &FlakeEvalTarget,
        _shards: Vec<ShardSpec>,
        _wildcards: &[String],
        _run_overrides: Option<&str>,
        _dependencies: &dyn EvalDependencies,
        _found: FoundDerivations<'_>,
    ) -> Result<FlakeDiscovery> {
        anyhow::bail!("this resolver cannot list given shards")
    }

    async fn fingerprint(&self, _eval_target: &FlakeEvalTarget) -> Result<Option<String>> {
        Ok(None)
    }

    async fn compute_flake_lock(
        &self,
        _eval_target: &FlakeEvalTarget,
        _updated_inputs: Vec<String>,
        _dependencies: &dyn EvalDependencies,
    ) -> Result<String> {
        anyhow::bail!("this resolver cannot lock flakes")
    }

    async fn dependency_descriptions(
        &self,
        _eval_target: &FlakeEvalTarget,
        _query: DependencyDescriptionQuery,
        _dependencies: &dyn EvalDependencies,
    ) -> Result<Vec<DerivationMetaReport>> {
        anyhow::bail!("this resolver cannot describe dependencies")
    }

    async fn release_evaluators(&self);

    async fn release_all_idle_evaluators(&self);
}
