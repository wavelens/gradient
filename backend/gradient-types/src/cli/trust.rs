/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
use gradient_derive::config_group;

#[config_group("trust")]
#[derive(Args, Debug, Clone)]
pub struct TrustArgs {
    /// Isolate the stored build results of each project from other projects. Turn on this option if users of an instance don't trust each other. All projects use .drv files and content-addressed paths from any project, plus paths with a signature from a public cache when the option is off. A project can also record a stored path as its own when workers for that project report the path as already stored. A project can use only paths from the project itself or from a cache that the project can read when the option is on. A worker can work for only one project when the option is on, because all jobs on a worker share one Nix store. The server stores that project at the first connection of the worker. HTTP uploads and SSH copies must send referenced paths first if the option is on. The server refuses a path if a path it refers to is not in the target cache, not trusted by the project and not signed by a public cache. Build requests over SSH can only name .drv files and input sources that the project stored or can read from a cache if the option is on. Paths that a project recorded before remain after a later switch of the option from off to on.
    #[arg(default_value = "false")]
    pub isolate_projects: bool,
    /// Use this option to hide users, teams and private names from people who don't work together. Turn on this option when unknown people can sign up. Search results include users only for an exact username or email address. Team lists show only a user's own teams. Team members see a private project of the team only if they can open the project. Only people who manage the members of a project or cache see superusers in its access list and only people who manage the workers of a project see worker URLs. Superusers still see everything.
    #[arg(default_value = "false")]
    pub restrict_listings: bool,
    /// Stop projects of deactivated users. A project starts no new evaluation while every person with the `triggerEvaluation` permission has a deactivated account. This applies to triggers, webhooks and actions. The server also refuses API keys and SSH keys of the project. Such API keys can still read private caches and Nix channels through basic authentication. Evaluations that already exist continue. Projects without any person with the permission, for example projects from the state file, are not affected. Turn on this option when unknown people can sign up.
    #[arg(default_value = "false")]
    pub require_active_evaluator: bool,
}
