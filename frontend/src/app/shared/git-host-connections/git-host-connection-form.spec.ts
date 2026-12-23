/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { GitHostConnectionResponse } from '@core/models';
import {
  GitHostConnectionFormContext,
  createGitHostConnectionRequest,
  effectiveReportsStatus,
  emptyGitHostConnectionForm,
  gitHostBaseUrl,
  gitHostConnectionFormErrors,
  gitHostConnectionFormFromResponse,
  gitHostConnectionNameFromHost,
  hasNonDefaultAdvancedSettings,
  patchGitHostConnectionRequest,
} from './git-host-connection-form';

const creating: GitHostConnectionFormContext = { editing: null, existingNames: [] };

const existing: GitHostConnectionResponse = {
  id: 'c1',
  owner: { type: 'project', name: 'acme' },
  name: 'git-example',
  display_name: 'git-example',
  git_host_type: 'forgejo',
  base_url: 'https://git.example.com',
  receives_events: true,
  reports_status: true,
  can_manage: true,
  access_token_refreshes_automatically: false,
  refused_signature_count: 0,
  task_count: 2,
  managed: false,
  has_secret: true,
  has_access_token: true,
  allowed_ips: [],
  created_by: 'u1',
  created_at: '2026-01-01T00:00:00Z',
};

describe('form to connect to a git host', () => {
  it('shortens repository URL to host URL', () => {
    expect(gitHostBaseUrl('https://git.example.com/acme/app.git')).toBe('https://git.example.com');
    expect(gitHostBaseUrl('git@git.example.com:acme/app.git')).toBe('https://git.example.com');
    expect(gitHostBaseUrl('ssh://git@git.example.com:2222/acme/app.git')).toBe('https://git.example.com');
    expect(gitHostBaseUrl('http://git.example.com:8080/acme/app.git')).toBe('http://git.example.com:8080');
  });

  it('keeps the path of an address that is no repository URL', () => {
    expect(gitHostBaseUrl('https://example.com/forgejo/')).toBe('https://example.com/forgejo');
    expect(gitHostBaseUrl('https://example.com/tools/gitlab')).toBe('https://example.com/tools/gitlab');
  });

  it('prefills type and host from the repository URL', () => {
    const form = emptyGitHostConnectionForm({ base_url: 'https://gitlab.com/acme/app' });
    expect(form.base_url).toBe('https://gitlab.com');
    expect(form.git_host_type).toBe('gitlab');
  });

  it('derives an unused name from the host', () => {
    expect(gitHostConnectionNameFromHost('https://git.example.com', [])).toBe('git-example');
    expect(gitHostConnectionNameFromHost('https://git.example.com', ['git-example'])).toBe('git-example-2');
  });

  it('requires a host URL and rejects a name already used by another connection', () => {
    const form = { ...emptyGitHostConnectionForm(), name: 'taken' };
    expect(gitHostConnectionFormErrors(form, { editing: null, existingNames: ['taken'] })).toEqual({
      base_url: 'Enter the Host URL.',
      name: "This owner can't have two connections with the same name.",
    });
  });

  it('keeps the token optional, reports status only with a token and denies connections that lack capabilities', () => {
    const form = { ...emptyGitHostConnectionForm({ base_url: 'https://git.example.com' }), reports_status: true };
    expect(gitHostConnectionFormErrors(form, creating)).toEqual({});
    expect(effectiveReportsStatus(form, creating)).toBe(false);
    expect(effectiveReportsStatus({ ...form, access_token: 'tok' }, creating)).toBe(true);
    expect(gitHostConnectionFormErrors({ ...form, receives_events: false }, creating).capabilities).toBeDefined();
  });

  it('reports status by default once an edit adds a token to a connection that had none', () => {
    const eventsOnly = { ...existing, has_access_token: false, reports_status: false };
    const context = { editing: eventsOnly, existingNames: ['git-example'] };
    const form = { ...gitHostConnectionFormFromResponse(eventsOnly), access_token: 'tok' };
    expect(patchGitHostConnectionRequest(form, eventsOnly, context)).toEqual({ access_token: 'tok', reports_status: true });
  });

  it('asks for a token when a connection without one would have no capability', () => {
    const form = { ...emptyGitHostConnectionForm({ base_url: 'https://git.example.com' }), receives_events: false };
    expect(gitHostConnectionFormErrors(form, creating).capabilities).toBe('Turn on receiving events, or enter an access token to report status.');
    expect(gitHostConnectionFormErrors({ ...form, access_token: 'tok', reports_status: false }, creating).capabilities).toBe(
      'Turn on receiving events or reporting status.',
    );
  });

  it('stops reporting status when an edit deletes the stored token', () => {
    const context = { editing: existing, existingNames: ['git-example'] };
    const moved = { ...gitHostConnectionFormFromResponse(existing), base_url: 'https://other.example.com' };
    expect(effectiveReportsStatus(gitHostConnectionFormFromResponse(existing), context)).toBe(true);
    expect(effectiveReportsStatus(moved, context)).toBe(false);
    expect(patchGitHostConnectionRequest(moved, existing, context).reports_status).toBe(false);
  });

  it('creates with the derived name and reports status exactly when the request has an access token', () => {
    const form = { ...emptyGitHostConnectionForm({ base_url: 'https://git.example.com/acme/app' }), access_token: ' tok ' };
    expect(createGitHostConnectionRequest(form, creating)).toEqual({
      name: 'git-example',
      git_host_type: 'forgejo',
      base_url: 'https://git.example.com',
      receives_events: true,
      reports_status: true,
      access_token: 'tok',
      allowed_ips: [],
    });
    expect(createGitHostConnectionRequest({ ...form, access_token: '' }, creating).reports_status).toBe(false);
  });

  it('patches only changed fields', () => {
    const form = { ...gitHostConnectionFormFromResponse(existing), display_name: 'Example', reports_status: false };
    const context = { editing: existing, existingNames: ['git-example'] };
    expect(gitHostConnectionFormErrors(form, context)).toEqual({});
    expect(patchGitHostConnectionRequest(form, existing, context)).toEqual({ display_name: 'Example', reports_status: false });
  });

  it('sends allowed repository hosts only as bare host names and only when they changed', () => {
    const form = { ...emptyGitHostConnectionForm({ base_url: 'https://git.example.com' }), allowed_repository_hosts: 'ssh.example.com\n' };
    expect(createGitHostConnectionRequest(form, creating).allowed_repository_hosts).toEqual(['ssh.example.com']);
    expect(gitHostConnectionFormErrors({ ...form, allowed_repository_hosts: 'ssh://ssh.example.com:22' }, creating).allowed_repository_hosts).toBe(
      'Not a hostname: ssh://ssh.example.com:22',
    );
    const saved = { ...existing, allowed_repository_hosts: ['ssh.example.com'] };
    const context = { editing: saved, existingNames: ['git-example'] };
    expect(patchGitHostConnectionRequest(gitHostConnectionFormFromResponse(saved), saved, context)).toEqual({});
    expect(patchGitHostConnectionRequest({ ...gitHostConnectionFormFromResponse(saved), allowed_repository_hosts: '' }, saved, context)).toEqual({
      allowed_repository_hosts: [],
    });
  });

  it('detects advanced settings only when one setting is not the default', () => {
    const context = { editing: existing, existingNames: [] };
    const saved = gitHostConnectionFormFromResponse(existing);
    expect(hasNonDefaultAdvancedSettings(emptyGitHostConnectionForm(), creating)).toBe(false);
    expect(hasNonDefaultAdvancedSettings(saved, context)).toBe(false);
    expect(hasNonDefaultAdvancedSettings({ ...saved, reports_status: false }, context)).toBe(true);
    expect(hasNonDefaultAdvancedSettings({ ...saved, display_name: 'Example' }, context)).toBe(true);
    expect(hasNonDefaultAdvancedSettings({ ...saved, receives_events: false }, context)).toBe(true);
    expect(hasNonDefaultAdvancedSettings({ ...saved, secret: 'whsec' }, context)).toBe(true);
    expect(hasNonDefaultAdvancedSettings({ ...saved, allowed_ips: '10.0.0.0/8' }, context)).toBe(true);
  });
});
