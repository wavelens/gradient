/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use gradient_derivation::Derivation;
use gradient_sources::{
    AttrError, DerivationResolver, EvalDependencies, FlakeDiscovery, FlakeEvalTarget,
    FoundDerivations, ResolvedDerivation,
};
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Default)]
pub struct FakeDerivationResolver {
    flake_attrs: Mutex<HashMap<String, Vec<String>>>,
    flake_errors: Mutex<HashMap<String, Vec<AttrError>>>,
    drv_paths: Mutex<HashMap<(String, String), String>>,
    derivations: Mutex<HashMap<String, Derivation>>,
    features: Mutex<HashMap<String, (String, Vec<String>)>>,
    releases: Mutex<usize>,
    fingerprint: Option<String>,
    flake_lock: Option<String>,
}

impl FakeDerivationResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_fingerprint(self, fingerprint: impl Into<String>) -> Self {
        Self {
            fingerprint: Some(fingerprint.into()),
            ..self
        }
    }

    pub fn with_flake_lock(self, flake_lock: impl Into<String>) -> Self {
        Self {
            flake_lock: Some(flake_lock.into()),
            ..self
        }
    }

    pub fn with_flake_attrs(self, flake: impl Into<String>, attrs: Vec<String>) -> Self {
        self.flake_attrs.lock().unwrap().insert(flake.into(), attrs);
        self
    }

    pub fn with_flake_errors(self, flake: impl Into<String>, errors: Vec<AttrError>) -> Self {
        self.flake_errors
            .lock()
            .unwrap()
            .insert(flake.into(), errors);
        self
    }

    pub fn with_drv_path(
        self,
        flake: impl Into<String>,
        attr: impl Into<String>,
        drv_path: impl Into<String>,
    ) -> Self {
        self.drv_paths
            .lock()
            .unwrap()
            .insert((flake.into(), attr.into()), drv_path.into());
        self
    }

    pub fn with_derivation(self, drv_path: impl Into<String>, drv: Derivation) -> Self {
        self.derivations
            .lock()
            .unwrap()
            .insert(drv_path.into(), drv);
        self
    }

    pub fn releases(&self) -> usize {
        *self.releases.lock().unwrap()
    }

    pub fn with_features(
        self,
        drv_path: impl Into<String>,
        arch: impl Into<String>,
        features: Vec<String>,
    ) -> Self {
        self.features
            .lock()
            .unwrap()
            .insert(drv_path.into(), (arch.into(), features));
        self
    }
}

#[async_trait]
impl DerivationResolver for FakeDerivationResolver {
    async fn list_flake_derivations(
        &self,
        eval_target: &FlakeEvalTarget,
        _wildcards: Vec<String>,
        _run_overrides: Option<&str>,
        _dependencies: &dyn EvalDependencies,
        found: FoundDerivations<'_>,
    ) -> Result<FlakeDiscovery> {
        let repository = &eval_target.repository;
        let attrs = self
            .flake_attrs
            .lock()
            .unwrap()
            .get(repository)
            .cloned()
            .unwrap_or_default();
        let drv_paths = self.drv_paths.lock().unwrap();
        let derivations: Vec<ResolvedDerivation> = attrs
            .into_iter()
            .map(|attr| {
                let resolved = drv_paths
                    .get(&(repository.clone(), attr.clone()))
                    .cloned()
                    .map(|drv_path| gradient_sources::Resolved {
                        drv_path,
                        licenses: vec![],
                        exec: None,
                    })
                    .ok_or_else(|| anyhow!("no fake drv path for {}#{}", repository, attr));
                (attr, resolved)
            })
            .collect();
        found(derivations);
        Ok(FlakeDiscovery {
            warnings: vec![],
            errors: self
                .flake_errors
                .lock()
                .unwrap()
                .get(repository)
                .cloned()
                .unwrap_or_default(),
            ..Default::default()
        })
    }

    async fn fingerprint(&self, _eval_target: &FlakeEvalTarget) -> Result<Option<String>> {
        Ok(self.fingerprint.clone())
    }

    async fn compute_flake_lock(
        &self,
        _eval_target: &FlakeEvalTarget,
        _updated_inputs: Vec<String>,
        _dependencies: &dyn EvalDependencies,
    ) -> Result<String> {
        self.flake_lock
            .clone()
            .ok_or_else(|| anyhow!("no fake flake.lock"))
    }

    async fn release_evaluators(&self) {
        *self.releases.lock().unwrap() += 1;
    }

    async fn get_derivation(&self, drv_path: String) -> Result<Derivation> {
        self.derivations
            .lock()
            .unwrap()
            .get(&drv_path)
            .cloned()
            .ok_or_else(|| anyhow!("no fake derivation for {}", drv_path))
    }

    async fn get_features(&self, drv_path: String) -> Result<(String, Vec<String>)> {
        Ok(self
            .features
            .lock()
            .unwrap()
            .get(&drv_path)
            .cloned()
            .unwrap_or((gradient_types::BUILTIN_ARCH.to_string(), vec![])))
    }
}
