/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { StartedByKey, TriggerType } from '@core/models';

export function getCiTriggerTypeLabel(type: TriggerType): string {
  switch (type) {
    case 'polling': return 'New commits';
    case 'reporter_push': return 'Push';
    case 'reporter_pull_request': return 'Pull request';
    case 'reporter_pull_request_comment': return 'Pull request comment';
    case 'time': return 'Schedule (cron)';
    case 'post_request': return 'POST request';
    case 'nix_channel_polling': return 'Nix channel';
  }
}

export function getEvaluationTriggerLabel(evaluation: {
  trigger?: { type: TriggerType } | null;
  triggered_by?: string | null;
  started_by_key?: StartedByKey | null;
  pr_number?: number | null;
}): string {
  const type = evaluation.trigger?.type;
  const kind = !type
    ? 'Manual'
    : type === 'reporter_pull_request' || type === 'reporter_pull_request_comment'
      ? ['PR', evaluation.pr_number && `#${evaluation.pr_number}`].filter(Boolean).join(' ')
      : getCiTriggerTypeLabel(type);

  if (evaluation.started_by_key) return `${kind} · started by ${evaluation.started_by_key.name}`;
  return evaluation.triggered_by ? `${kind} · ${evaluation.triggered_by}` : kind;
}

export function getKeyKindLabel(evaluation: { started_by_key?: StartedByKey | null }): string | null {
  switch (evaluation.started_by_key?.kind) {
    case 'api_key': return 'API Key';
    case 'ssh_key': return 'SSH Key';
    default: return null;
  }
}
