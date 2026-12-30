/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { HistoryAnswer, PackageField, PackageRow, SbomPackageDetails, UnknownDependencyReason, ValueOrigin } from '@core/models';
import { toDisplayFilePath } from '@shared/text';
import { contentsQuestionLabel, describeAnswerValue, packageFieldLabels } from '../answer-package-descriptions';

export interface EditablePackageValue {
  field: PackageField;
  question: string | null;
  label: string;
  value: string | null;
  origin: string | null;
}

export function missingPackageText({ name, version }: Pick<PackageRow, 'name' | 'version'>): string {
  return `${[name, version].filter(Boolean).join(' ')} is no longer in this release.`;
}

export function valueOriginLabel(source: ValueOrigin): string {
  switch (source.type) {
    case 'answer': {
      const answered = source.user ? `Answered by ${source.user}` : 'Answered';
      return source.reason ? `${answered}: ${source.reason}` : answered;
    }
    case 'manifest':
    case 'lock_file':
      return `From ${toDisplayFilePath(source.path).split('/').pop()}`;
    case 'nixpkgs':
      return 'From nixpkgs';
    case 'derivation':
      return 'From the Nix build';
    case 'source_url':
      return 'From the source URL';
    case 'uploaded_sbom':
      return 'From an uploaded SBOM';
    case 'product_settings':
      return 'From the product settings';
    case 'first_stored_date':
      return 'Date of the first build';
    case 'gradient_knowledge':
      return 'Known by Gradient';
    case 'task_repository_commit':
      return 'From the commit';
  }
}

export function formatUnknownReason(reason: UnknownDependencyReason): string {
  switch (reason.type) {
    case 'not_delivered':
      return 'Not delivered with the product';
    case 'store_path_not_assigned_or_cached':
      return 'A needed store path is not in the caches or belongs to no package';
    case 'missing_dependencies':
      return `${toDisplayFilePath(reason.path).split('/').pop()} does not list all of them`;
    case 'uploaded_sbom':
      return 'The uploaded SBOM does not list all of them';
    case 'typed_in_form':
      return 'Package added by hand';
    case 'source_without_dependency_info':
      return 'No file lists them';
  }
}

export function listEditableValues(details: SbomPackageDetails): EditablePackageValue[] {
  const answered = (field: PackageField) => details.answers.some((answer) => answer.field === field);
  const typed = (field: 'declared_license' | 'purl' | 'cpe' | 'source_url'): EditablePackageValue => ({
    field, question: null, label: packageFieldLabels[field], value: details[field] ?? null, origin: answered(field) ? 'Answered' : null,
  });
  const sourced = (field: 'name' | 'version' | 'license'): EditablePackageValue => {
    const found = details[field];
    return { field, question: null, label: packageFieldLabels[field], value: found?.value ?? null, origin: found ? valueOriginLabel(found.source) : null };
  };
  const creator = details.creator;
  const creatorRow: EditablePackageValue = {
    field: 'creator',
    question: null,
    label: packageFieldLabels.creator,
    value: creator ? (creator.name ? `${creator.name} <${creator.email_or_url}>` : creator.email_or_url) : null,
    origin: creator ? valueOriginLabel(creator.source) : null,
  };
  const contents = details.answers.filter(({ field, displayed_question: asked }) => field === 'contents' && asked).map(({ question, value, reason }: HistoryAnswer): EditablePackageValue => ({
    field: 'contents', question: question ?? null, label: contentsQuestionLabel(question), value: describeAnswerValue(value), origin: reason ? `Answered: ${reason}` : 'Answered',
  }));
  return [
    sourced('name'),
    sourced('version'),
    sourced('license'),
    typed('declared_license'),
    creatorRow,
    typed('purl'),
    typed('cpe'),
    ...(details.delivered ? [typed('source_url')] : []),
    ...contents,
  ];
}
