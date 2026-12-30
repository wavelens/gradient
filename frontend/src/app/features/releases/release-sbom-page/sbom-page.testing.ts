/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { onTestFinished, vi } from 'vitest';
import type { AnswerGroup, OpenQuestion, PackageRow, PublishedSbom, ReleaseSbomResponse, SaveAnswersResponse, SbomPackageDetails } from '@core/models';

export function buildOpenQuestion(fields: Partial<OpenQuestion> = {}): OpenQuestion {
  return {
    package: 'ring@0.17.8',
    kind: { type: 'missing_license' },
    field: 'license',
    question: null,
    file: null,
    has_lock_file: false,
    suggestions: [],
    suggestions_differ: false,
    other_package_ids: [],
    same_license_file: [],
    missing_dependency_names: [],
    release_scope: { type: 'all_products' },
    ...fields,
  };
}

export function buildPackageRow(id: string, fields: Partial<PackageRow> = {}): PackageRow {
  const at = id.lastIndexOf('@');
  return {
    id,
    name: at > 0 ? id.slice(0, at) : id,
    version: at > 0 ? id.slice(at + 1) : null,
    license: null,
    creator: null,
    depends_on: [],
    question_count: 0,
    delivered: true,
    from_product_settings: false,
    license_lookup_available: true,
    dependencies_unknown: false,
    lacks_cpe_and_registry: false,
    ...fields,
  };
}

export function buildSaveAnswersReply(fields: Partial<SaveAnswersResponse['sbom']> = {}, answerGroup = 'g1'): SaveAnswersResponse {
  return { answer_group_id: answerGroup, sbom: { ...buildSbomPage({ change_key: 'k2', ...fields }), all_packages_returned: false, removed_packages: [], ...fields } };
}

export function buildSbomPage(fields: Partial<ReleaseSbomResponse> = {}): ReleaseSbomResponse {
  const questions = fields.questions ?? [];
  const total = fields.packages?.length ?? 0;
  return {
    state: { type: 'ready', open_questions: questions.length, open_questions_can_change: false, all_packages_known: true },
    evaluation: 'e1',
    change_key: 'k1',
    packages_being_read: false,
    license_lookup_host: 'deps.acme.example',
    product_license: null,
    totals: { licenses: { done: total, total }, creators: { done: total, total }, contents: { done: total, total } },
    licenses: [],
    questions,
    roots: [],
    packages: [],
    unread_lock_files: [],
    release_scope: { type: 'this_release_and_later', below_version: null },
    releases_by_version: [{ id: 'r1', version: '2.4.0' }],
    ...fields,
  };
}

export function buildPackageDetails(id: string, fields: Partial<SbomPackageDetails> = {}): SbomPackageDetails {
  const { name, version } = buildPackageRow(id);
  return {
    id,
    name: { value: name, source: { type: 'derivation' } },
    version: version === null || version === undefined ? null : { value: version, source: { type: 'derivation' } },
    license: null,
    declared_license: null,
    creator: null,
    purl: `pkg:generic/${id}`,
    cpe: null,
    source_url: null,
    store_paths: [],
    files: [],
    file_count: 0,
    path_from_product: [id],
    depends_on: [],
    unknown_dependency_reason: null,
    delivered: true,
    license_files: [],
    answers: [],
    release_scope: { type: 'all_products' },
    ...fields,
  };
}

export function buildDefaultSavedAnswerGroup(fields: Partial<AnswerGroup> = {}): AnswerGroup {
  return {
    answer_group_id: 'g1',
    user: 'owner',
    created_at: '2026-12-12T10:00:00',
    undone_by: null,
    undone_at: null,
    release_scope: { type: 'all_products' },
    other_releases: [],
    answers: [{ package: 'cargo:ring', field: 'license', question: null, value: { type: 'text', text: 'MIT' }, reason: null }],
    ...fields,
  };
}

export function buildPublishedSbomVersion(fields: Partial<PublishedSbom> = {}): PublishedSbom {
  return {
    document_version: 1,
    published_at: '2026-12-12T10:00:00',
    published_by: 'owner',
    published_by_key: null,
    complete: true,
    open_questions: 0,
    unknown_dependency_package_count: 0,
    reason: null,
    cyclonedx_signature: 'main:c2lnbmF0dXJlLWN5Y2xvbmVkeA==',
    spdx_signature: 'main:c2lnbmF0dXJlLXNwZHg=',
    public_key: 'main:cHVibGljLWtleQ==',
    attachment_status: 'Attached',
    attachment_message: null,
    attachment_url: 'https://git.example/acme/gateway/releases/tag/v2.4.0',
    changes: null,
    ...fields,
  };
}

export function mockPhoneWidth(): void {
  vi.stubGlobal('matchMedia', () => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() }));
  onTestFinished(() => void vi.unstubAllGlobals());
}
