/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod admin;
pub mod api_key_commands;
pub mod attr_spec;
pub mod base;
pub mod build;
#[cfg(feature = "nix")]
pub mod build_nix;
pub mod builds;
pub mod builds_log;
pub mod cache;
pub mod cache_nar;
pub mod cache_sharing;
pub mod cache_upload;
#[cfg(feature = "nix")]
pub mod cache_upload_nix;
pub mod cache_upstream;
pub mod completion;
pub mod delete_with_published_sboms;
pub mod download;
#[cfg(feature = "eval")]
pub mod eval;
pub mod evaluation;
pub mod exec_job_commands;
pub mod generate;
pub mod git_host_connection;
pub mod live_events;
pub mod logged_in_user_account_group_commands;
pub mod logs;
pub mod logstream;
pub mod mcp;
pub mod mcp_command_run_decisions;
pub mod poll_evaluation_until_finished;
pub mod pr;
pub mod project;
pub mod run;
mod run_forward;
mod run_logs;
mod run_terminal;
mod run_waiting;
pub mod saved_account_commands;
pub mod sbom;
pub mod search_command;
mod source_upload;
pub mod task;
pub mod task_subcommands;
pub mod team;
pub mod user_access;
pub mod watch;
pub mod webhook;
pub mod worker;

#[derive(clap::Args, Debug)]
pub struct NoOwnerArguments {}
