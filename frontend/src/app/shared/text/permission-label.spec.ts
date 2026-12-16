/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { permissionLabel, permissionLabelWithCapitalizedFirstLetter, summarizePermissions } from './permission-label';

describe('permissionLabel', () => {
  it('splits camel case into lowercase words', () => {
    expect(permissionLabel('TriggerEvaluation')).toBe('trigger evaluation');
    expect(permissionLabel('View')).toBe('view');
  });

  it('keeps an acronym together and in upper case', () => {
    expect(permissionLabel('ManageSSHKeys')).toBe('manage SSH keys');
    expect(permissionLabel('manageSshKey')).toBe('manage SSH key');
    expect(permissionLabel('manageProjectApiAndLoginKeys')).toBe('manage project API and login keys');
  });

  it('reads snake case the same way', () => {
    expect(permissionLabel('edit_task')).toBe('edit task');
  });

  it('names both webhook permissions by the event notifications they manage', () => {
    expect(permissionLabel('manageWebhooks')).toBe('manage event notifications');
    expect(permissionLabel('manageCacheWebhooks')).toBe('manage event notifications');
  });

  it('capitalises the first letter for a picker option', () => {
    expect(permissionLabelWithCapitalizedFirstLetter('manageSshKey')).toBe('Manage SSH key');
    expect(permissionLabelWithCapitalizedFirstLetter('viewProject')).toBe('View project');
  });
});

describe('summarizePermissions', () => {
  it('joins the verbs of one resource', () => {
    expect(summarizePermissions(['viewCache', 'readStore', 'writeStore'])).toBe('view, read & write cache');
    expect(summarizePermissions(['viewProject', 'deleteProject'])).toBe('view & delete project');
    expect(summarizePermissions(['viewProject'])).toBe('view project');
  });

  it('separates resources and counts the ones over the limit', () => {
    const ids = ['viewProject', 'deleteProject', 'editTask', 'manageWorkers', 'manageMembers'];
    expect(summarizePermissions(ids)).toBe('view & delete project · edit task · manage workers · manage members');
    expect(summarizePermissions(ids, 2)).toBe('view & delete project · edit task · +2 more');
  });

  it('names one verb once when two ids share a label', () => {
    expect(summarizePermissions(['manageWebhooks', 'manageCacheWebhooks'])).toBe('manage event notifications');
  });

  it('says so when there is nothing to summarize', () => {
    expect(summarizePermissions([])).toBe('No permissions');
  });
});
