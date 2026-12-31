/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::build_request_task::is_build_request_task;
use gradient_types::flake_url::repository_url_key;
use gradient_types::*;
use gradient_wire::types::CompileCache;
use sha2::{Digest, Sha256};

pub(super) struct AwaitingBuildEvaluation<'a> {
    pub evaluation: &'a MEvaluation,
    pub task: Option<&'a MTask>,
    pub entry_point_names: Vec<&'a str>,
}

pub(super) fn compile_cache_settings_for_build(
    waiting: &[AwaitingBuildEvaluation<'_>],
    driving: EvaluationId,
    attempt: i32,
) -> Option<CompileCache> {
    let unfinished = || {
        waiting
            .iter()
            .filter(|waiting| !waiting.evaluation.status.is_terminal())
    };
    let every_task_allows_it = unfinished().all(|waiting| {
        waiting
            .task
            .is_some_and(|task| task.enable_compile_cache && !is_build_request_task(task))
    });
    if attempt > 0 || !every_task_allows_it {
        return None;
    }

    let AwaitingBuildEvaluation {
        evaluation, task, ..
    } = unfinished().find(|waiting| waiting.evaluation.id == driving)?;
    let task = (*task)?;
    let saving_branch = branch_key::merge_queue_target_branch(&evaluation.branch)
        .map(branch_key::branch)
        .or_else(|| {
            (branch_key::is_branch(&evaluation.branch)
                || branch_key::pull_request_number(&evaluation.branch).is_some())
            .then(|| evaluation.branch.clone())
        });
    let own_folder = saving_branch
        .filter(|_| !evaluation.is_from_fork_pull_request)
        .map(|branch| branch_cache_folder_name(task, &branch));
    let target_branch_folder = evaluation
        .pr_base_branch_name
        .as_deref()
        .map(|branch| branch_cache_folder_name(task, &branch_key::branch(branch)));
    let read_folder_names: Vec<String> = own_folder
        .iter()
        .cloned()
        .chain(target_branch_folder)
        .collect();
    if read_folder_names.is_empty() {
        return None;
    }

    let mut entry_point_names = unfinished()
        .flat_map(|waiting| &waiting.entry_point_names)
        .peekable();
    Some(CompileCache {
        read_folder_names,
        save_folder: own_folder
            .filter(|_| unfinished().all(|waiting| !waiting.evaluation.is_from_fork_pull_request)),
        incremental: entry_point_names.peek().is_some()
            && entry_point_names.all(|name| name.starts_with("checks.")),
    })
}

fn branch_cache_folder_name(task: &MTask, branch: &str) -> String {
    let repository = repository_url_key(&task.repository).unwrap_or(task.repository.clone());
    let project = task.project.to_string();
    let digest = Sha256::digest([project.as_str(), &repository, branch].join("\0"));
    hex::encode(&digest[..16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_entity::ids::CommitId;
    use gradient_fixtures::rows;

    fn task_with_cache() -> MTask {
        MTask {
            id: TaskId::now_v7(),
            repository: "https://git.example.com/acme/app.git".into(),
            enable_compile_cache: true,
            ..rows::task()
        }
    }

    fn evaluation_of(task: &MTask, branch: String) -> MEvaluation {
        MEvaluation {
            branch,
            status: EvaluationStatus::Building,
            ..rows::queued_evaluation(task.id, CommitId::now_v7())
        }
    }

    fn push_to_main(task: &MTask) -> MEvaluation {
        evaluation_of(task, branch_key::branch("main"))
    }

    fn pull_request_7(task: &MTask) -> MEvaluation {
        MEvaluation {
            pr_base_branch_name: Some("main".into()),
            ..evaluation_of(task, branch_key::pull_request(7))
        }
    }

    fn fork_pull_request_7(task: &MTask) -> MEvaluation {
        MEvaluation {
            is_from_fork_pull_request: true,
            allows_project_credentials_and_privileged_actions: true,
            repository: "https://git.example.com/someone/app.git".into(),
            ..pull_request_7(task)
        }
    }

    fn waiting<'a>(evaluation: &'a MEvaluation, task: &'a MTask) -> AwaitingBuildEvaluation<'a> {
        AwaitingBuildEvaluation {
            evaluation,
            task: Some(task),
            entry_point_names: Vec::new(),
        }
    }

    fn settings_of_one(evaluation: &MEvaluation, task: &MTask) -> Option<CompileCache> {
        compile_cache_settings_for_build(&[waiting(evaluation, task)], evaluation.id, 0)
    }

    fn main_folder(task: &MTask) -> String {
        branch_cache_folder_name(task, &branch_key::branch("main"))
    }

    fn pull_request_folder(task: &MTask) -> String {
        branch_cache_folder_name(task, &branch_key::pull_request(7))
    }

    #[test]
    fn target_branch_uses_its_own_folder() {
        let task = task_with_cache();
        assert_eq!(
            settings_of_one(&push_to_main(&task), &task),
            Some(CompileCache {
                read_folder_names: vec![main_folder(&task)],
                save_folder: Some(main_folder(&task)),
                incremental: false,
            })
        );
    }

    #[test]
    fn pull_request_starts_from_the_target_branch() {
        let task = task_with_cache();
        let settings = settings_of_one(&pull_request_7(&task), &task).expect("the cache is on");
        assert_eq!(
            settings.read_folder_names,
            [pull_request_folder(&task), main_folder(&task)]
        );
        assert_eq!(settings.save_folder, Some(pull_request_folder(&task)));
        assert_ne!(pull_request_folder(&task), main_folder(&task));
    }

    #[test]
    fn merge_queue_uses_the_folder_of_the_target_branch() {
        let task = task_with_cache();
        let queued = branch_key::branch("gh-readonly-queue/main/pr-7-0a1b2c");
        assert_eq!(
            settings_of_one(&evaluation_of(&task, queued), &task),
            Some(CompileCache {
                read_folder_names: vec![main_folder(&task)],
                save_folder: Some(main_folder(&task)),
                incremental: false,
            })
        );
    }

    #[test]
    fn fork_saves_nothing() {
        let task = task_with_cache();
        let settings =
            settings_of_one(&fork_pull_request_7(&task), &task).expect("the cache is on");
        assert_eq!(settings.read_folder_names, [main_folder(&task)]);
        assert_eq!(settings.save_folder, None);
    }

    #[test]
    fn one_fork_among_the_waiting_evaluations_saves_nothing() {
        let task = task_with_cache();
        let (main, fork) = (push_to_main(&task), fork_pull_request_7(&task));
        let settings = compile_cache_settings_for_build(
            &[waiting(&main, &task), waiting(&fork, &task)],
            main.id,
            0,
        )
        .expect("the cache is on");
        assert_eq!(settings.read_folder_names, [main_folder(&task)]);
        assert_eq!(settings.save_folder, None);
    }

    #[test]
    fn one_task_without_the_switch_turns_the_cache_off() {
        let (on, off) = (
            task_with_cache(),
            MTask {
                enable_compile_cache: false,
                ..task_with_cache()
            },
        );
        let (first, second) = (push_to_main(&on), push_to_main(&off));
        assert_eq!(
            compile_cache_settings_for_build(
                &[waiting(&first, &on), waiting(&second, &off)],
                first.id,
                0
            ),
            None
        );
        let without_task = AwaitingBuildEvaluation {
            task: None,
            ..waiting(&second, &off)
        };
        assert_eq!(
            compile_cache_settings_for_build(&[waiting(&first, &on), without_task], first.id, 0),
            None
        );
    }

    #[test]
    fn finished_evaluations_have_no_say() {
        let (on, off) = (
            task_with_cache(),
            MTask {
                enable_compile_cache: false,
                ..task_with_cache()
            },
        );
        let running = push_to_main(&on);
        let finished = MEvaluation {
            status: EvaluationStatus::Completed,
            ..push_to_main(&off)
        };
        assert!(
            compile_cache_settings_for_build(
                &[waiting(&finished, &off), waiting(&running, &on)],
                running.id,
                0
            )
            .is_some()
        );
    }

    #[test]
    fn second_attempt_builds_without_the_cache() {
        let task = task_with_cache();
        let main = push_to_main(&task);
        assert_eq!(
            compile_cache_settings_for_build(&[waiting(&main, &task)], main.id, 1),
            None
        );
    }

    #[test]
    fn build_requests_use_no_cache() {
        let task = MTask {
            managed: true,
            name: gradient_db::build_request_task::BUILD_REQUEST_TASK_NAME.into(),
            ..task_with_cache()
        };
        assert_eq!(settings_of_one(&push_to_main(&task), &task), None);
    }

    #[test]
    fn a_commit_without_a_branch_uses_no_cache() {
        let task = task_with_cache();
        let pinned = evaluation_of(&task, branch_key::NO_BRANCH.into());
        assert_eq!(settings_of_one(&pinned, &task), None);
    }

    #[test]
    fn only_checks_are_incremental() {
        let task = task_with_cache();
        let (first, second) = (push_to_main(&task), pull_request_7(&task));
        for (first_names, second_names, incremental) in [
            (vec!["checks.x86_64-linux.clippy"], vec![], true),
            (
                vec!["checks.x86_64-linux.clippy"],
                vec!["checks.x86_64-linux.lint"],
                true,
            ),
            (
                vec!["checks.x86_64-linux.clippy"],
                vec!["packages.x86_64-linux.default"],
                false,
            ),
            (vec!["checksum"], vec![], false),
            (vec![], vec![], false),
        ] {
            let evaluations = [
                AwaitingBuildEvaluation {
                    entry_point_names: first_names.clone(),
                    ..waiting(&first, &task)
                },
                AwaitingBuildEvaluation {
                    entry_point_names: second_names.clone(),
                    ..waiting(&second, &task)
                },
            ];
            let settings = compile_cache_settings_for_build(&evaluations, first.id, 0)
                .expect("the cache is on");
            assert_eq!(
                settings.incremental, incremental,
                "{first_names:?} {second_names:?}"
            );
        }
    }

    #[test]
    fn repositories_never_share_a_folder() {
        let task = task_with_cache();
        let with_repository = |repository: &str| {
            main_folder(&MTask {
                repository: repository.into(),
                ..task.clone()
            })
        };
        let folder = main_folder(&task);
        assert_eq!(folder.len(), 32);
        assert!(folder.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(
            folder,
            with_repository("https://git.example.com/acme/other.git")
        );
        assert_ne!(
            with_repository("github:acme/app"),
            with_repository("github:acme/other")
        );
        assert_eq!(
            folder,
            with_repository("git+ssh://git@git.example.com/acme/app"),
            "two addresses of one repository share a folder"
        );
        assert_ne!(
            folder,
            main_folder(&MTask {
                project: ProjectId::now_v7(),
                ..task.clone()
            })
        );
    }
}
