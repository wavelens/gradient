/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::git_credentials::{
    GitOperationCredentials, run_blocking_libgit2_operation_with_git_credentials,
};
use super::git_network_limits::BlockingGitFetchOperationLimits;
use crate::SourceError;
use git2::Direction;
use gradient_types::{RepositoryUrl, branch_key};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchHead {
    pub branch: String,
    pub commit: Vec<u8>,
}

pub(in crate::git) struct AdvertisedRef {
    pub name: String,
    pub oid: Vec<u8>,
    pub symref_target: Option<String>,
}

#[cfg(test)]
pub(in crate::git) fn ls_remote_head(
    url: &RepositoryUrl,
    credentials: &GitOperationCredentials,
    branch: Option<&str>,
) -> Result<BranchHead, SourceError> {
    branch_head(&list_remote_refs(url, credentials)?, branch)
}

pub(in crate::git) fn list_remote_refs(
    url: &RepositoryUrl,
    credentials: &GitOperationCredentials,
) -> Result<Vec<AdvertisedRef>, SourceError> {
    let url = url.git_connection_url();
    run_blocking_libgit2_operation_with_git_credentials(
        credentials,
        BlockingGitFetchOperationLimits::server_operation_limits(),
        || list_refs_libgit2(url),
    )
}

fn list_refs_libgit2(url: &str) -> Result<Vec<AdvertisedRef>, SourceError> {
    let git_error = |e: git2::Error| SourceError::GitCommandFailed {
        stderr: e.message().to_string(),
    };
    let mut remote =
        git2::Remote::create_detached(url).map_err(|e| SourceError::GitCommand(e.to_string()))?;
    let conn = remote
        .connect_auth(Direction::Fetch, None, None)
        .map_err(git_error)?;
    Ok(advertised(conn.list().map_err(git_error)?))
}

fn advertised(list: &[git2::RemoteHead<'_>]) -> Vec<AdvertisedRef> {
    list.iter()
        .map(|head| AdvertisedRef {
            name: head.name().to_owned(),
            oid: head.oid().as_bytes().to_vec(),
            symref_target: head.symref_target().map(str::to_owned),
        })
        .collect()
}

pub(in crate::git) fn branch_head(
    refs: &[AdvertisedRef],
    branch: Option<&str>,
) -> Result<BranchHead, SourceError> {
    match branch {
        Some(name) => {
            tip_of(refs, branch_key::branch(name)).ok_or_else(|| SourceError::BranchNotFound {
                branch: name.to_owned(),
            })
        }
        None => default_branch_head(refs),
    }
}

pub(in crate::git) fn tag_commit(
    refs: &[AdvertisedRef],
    tag: &str,
) -> Result<Vec<u8>, SourceError> {
    let name = branch_key::tag(tag);
    let peeled = format!("{name}^{{}}");
    refs.iter()
        .find(|r| r.name == peeled)
        .or_else(|| refs.iter().find(|r| r.name == name))
        .map(|r| r.oid.clone())
        .ok_or_else(|| SourceError::TagNotFound {
            tag: tag.to_owned(),
        })
}

pub(in crate::git) fn ref_commit(
    refs: &[AdvertisedRef],
    name: Option<&str>,
) -> Result<Vec<u8>, SourceError> {
    let Some(name) = name else {
        return match head_ref(refs) {
            Some(head) => Ok(head.oid.clone()),
            None => default_branch_head(refs).map(|head| head.commit),
        };
    };
    branch_head(refs, Some(name))
        .map(|head| head.commit)
        .or_else(|_| tag_commit(refs, name))
        .or_else(|_| {
            let peeled = format!("{name}^{{}}");
            refs.iter()
                .find(|r| r.name == peeled)
                .or_else(|| refs.iter().find(|r| r.name == name))
                .map(|r| r.oid.clone())
                .ok_or_else(|| SourceError::BranchNotFound {
                    branch: name.to_owned(),
                })
        })
}

fn tip_of(refs: &[AdvertisedRef], name: String) -> Option<BranchHead> {
    let tip = refs.iter().find(|r| r.name == name)?;
    Some(BranchHead {
        commit: tip.oid.clone(),
        branch: name,
    })
}

fn head_ref(refs: &[AdvertisedRef]) -> Option<&AdvertisedRef> {
    refs.iter().find(|r| r.name == "HEAD")
}

fn default_branch_head(refs: &[AdvertisedRef]) -> Result<BranchHead, SourceError> {
    let Some(head) = head_ref(refs) else {
        return branches(refs)
            .next()
            .and_then(|first| tip_of(refs, first.name.clone()))
            .ok_or(SourceError::EmptyRemote);
    };
    let branch = head
        .symref_target
        .clone()
        .or_else(|| branch_at_commit(refs, &head.oid))
        .ok_or(SourceError::HeadWithoutBranch)?;
    Ok(BranchHead {
        branch,
        commit: head.oid.clone(),
    })
}

fn branches(refs: &[AdvertisedRef]) -> impl Iterator<Item = &AdvertisedRef> {
    refs.iter().filter(|r| branch_key::is_branch(&r.name))
}

fn branch_at_commit(refs: &[AdvertisedRef], commit: &[u8]) -> Option<String> {
    branches(refs)
        .find(|r| r.oid == commit)
        .map(|r| r.name.clone())
}
