/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { getCiTriggerTypeLabel, getEvaluationTriggerLabel, getKeyKindLabel } from './evaluation-trigger';

describe('evaluations started by a project or cache key', () => {
  it('names the key instead of a user and labels the key kind', () => {
    const viaApiKey = { trigger: null, triggered_by: null, started_by_key: { kind: 'api_key' as const, name: 'nixpkgs-review-gha' } };
    expect(getEvaluationTriggerLabel(viaApiKey)).toBe('Manual · started by nixpkgs-review-gha');
    expect(getKeyKindLabel(viaApiKey)).toBe('API Key');
    expect(getKeyKindLabel({ started_by_key: { kind: 'ssh_key', name: 'builder' } })).toBe('SSH Key');
    expect(getKeyKindLabel({ started_by_key: null })).toBeNull();
  });
});

describe('getEvaluationTriggerLabel', () => {
  it('names the trigger and the user who started the evaluation', () => {
    expect(getEvaluationTriggerLabel({ trigger: null, triggered_by: 'dave' })).toBe('Manual · dave');
    expect(getEvaluationTriggerLabel({ trigger: null })).toBe('Manual');
    expect(getEvaluationTriggerLabel({ trigger: { type: 'reporter_push' } })).toBe('Push');
    expect(getEvaluationTriggerLabel({ trigger: { type: 'reporter_pull_request' }, pr_number: 12 })).toBe('PR #12');
    expect(getEvaluationTriggerLabel({ trigger: { type: 'reporter_pull_request' } })).toBe('PR');
    expect(getEvaluationTriggerLabel({ trigger: { type: 'reporter_pull_request_comment' }, pr_number: 12, triggered_by: 'dave' })).toBe('PR #12 · dave');
    expect(getEvaluationTriggerLabel({ trigger: { type: 'time' } })).toBe('Schedule (cron)');
  });

  it('names a schedule trigger the same way in the trigger list and the evaluation', () => {
    expect(getCiTriggerTypeLabel('time')).toBe(getEvaluationTriggerLabel({ trigger: { type: 'time' } }));
  });
});
