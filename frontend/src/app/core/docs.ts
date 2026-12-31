/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

export const DOCS_URL = 'https://gradient.ci/docs/';

/** Every docs page the UI links to; a moved page or heading is renamed here once. */
export type DocLink =
  | 'concepts/caches/#using-a-cache'
  | 'concepts/caches/#upstream-types'
  | 'concepts/caches/#pull-through'
  | 'concepts/caches/#sharing'
  | 'concepts/evaluations-and-builds/#skipped-attributes'
  | 'concepts/projects-and-tasks/#project'
  | 'concepts/projects-and-tasks/#task'
  | 'concepts/projects-and-tasks/#concurrency'
  | 'concepts/projects-and-tasks/#repository-url'
  | 'concepts/triggers/'
  | 'concepts/triggers/#path-filters'
  | 'concepts/workers/#capabilities'
  | 'exec/phases-and-outputs/#metrics'
  | 'exec/pull-requests/#pull-request-comment'
  | 'exec/secrets/'
  | 'exec/secrets/#3-encrypt-repository-sops-files'
  | 'guides/actions/'
  | 'guides/artefacts/'
  | 'guides/cyber-resilience-act/#4-answer-the-questions'
  | 'guides/cyber-resilience-act/#signature-check'
  | 'guides/cyber-resilience-act/#unknown-dependencies'
  | 'guides/flake-updates/#1-track-the-inputs'
  | 'guides/flake-updates/#2-add-the-open-pr-action'
  | 'guides/gitea/#inbound-and-outbound'
  | 'guides/github/#1-register-the-github-app'
  | 'guides/github/#2-configure-the-server'
  | 'guides/github/#3-install-the-app'
  | 'guides/remote-worker/#1-pick-a-worker-id'
  | 'guides/remote-worker/#2-register-the-worker'
  | 'guides/remote-worker/#peers-file'
  | 'guides/sbom/#3-add-a-lock-file-reader'
  | 'guides/share-a-cache/#1-use-the-cache-on-a-machine'
  | 'guides/share-a-cache/#2-share-with-another-project'
  | 'guides/tasks-in-gradient-toml/'
  | 'guides/tasks-in-gradient-toml/#2-add-the-repository'
  | 'guides/tasks-in-gradient-toml/#fields'
  | 'reference/events/#event-families'
  | 'reference/events/#webhooks'
  | 'reference/scheduler-policies/'
  | 'reference/wildcards/'
  | 'ui/job-board/'
  | 'ui/job-board/#job-inspection'
  | 'ui/job-board/#resource-usage'
  | 'ui/job-board/#storage-metrics'
  | 'ui/job-board/#workers'
  | 'ui/members-and-roles/#project-roles'
  | 'ui/members-and-roles/#cache-roles'
  | 'ui/settings/#cache-settings';

export function docsUrl(link: DocLink): string {
  return DOCS_URL + link;
}
