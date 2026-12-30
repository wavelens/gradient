/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { EntryPointSummary, EvaluationSummary, ProductResponse, ReleaseSummary } from '@core/models';

export function buildReleaseSummary(fields: Partial<ReleaseSummary> = {}): ReleaseSummary {
  return {
    id: 'r1',
    product: 'gateway-id',
    version: '2.4.0',
    evaluation: 'e1',
    packages: ['packages.x86_64-linux.gateway'],
    reading_newer_build: false,
    failed_newest_commit: null,
    created_by: null,
    created_by_key: null,
    commit: '3f9c1aa',
    git_ref: 'v2.4.0',
    git_tag_name: 'v2.4.0',
    state: { type: 'ready', open_questions: 0, open_questions_can_change: false, all_packages_known: true },
    published: null,
    changed_since_published: false,
    unlisted_reason: null,
    uses_older_tag_build: false,
    ...fields,
  };
}

export function buildProduct(fields: Partial<ProductResponse> = {}): ProductResponse {
  return {
    id: 'gateway-id',
    name: 'gateway',
    customer_url: 'https://gradient.example/sbom/gateway-id',
    packages: ['packages.x86_64-linux.gateway'],
    tag_patterns: ['v*', '!*-rc*'],
    next_release_branch: 'main',
    publish_only_when_complete: false,
    attach_to_git_host_release: true,
    public_page: false,
    has_published_sbom: false,
    managed: false,
    builds_tags: true,
    builds_next_release_branch: true,
    receives_git_host_events: true,
    releases: [],
    more_releases: false,
    ...fields,
  };
}

export function buildReleaseEvaluation(id: string, fields: Partial<EvaluationSummary> = {}): EvaluationSummary {
  return {
    id,
    commit: '3f9c1aa0',
    git_ref: 'main',
    release_ready: true,
    status: 'Completed',
    only_evaluate: false,
    pr_number: null,
    created_at: '2026-12-01T13:02:00',
    total_builds: 1,
    builds: { completed: 1, failed: 0, building: 0, queued: 0, substituted: 0, aborted: 0, dependency_failed: 0 },
    ...fields,
  } as EvaluationSummary;
}

export function buildReleasePackage(name: string, fields: Partial<EntryPointSummary> = {}): EntryPointSummary {
  return {
    id: `entry-${name}`,
    build_id: `build-${name}`,
    derivation_path: `aaaa-${name}.drv`,
    eval: `packages.x86_64-linux.${name}`,
    version: null,
    build_status: 'Completed',
    ...fields,
  } as EntryPointSummary;
}
