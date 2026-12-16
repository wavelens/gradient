/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { CreateGitHostConnectionRequest, GitHostConnectionResponse, GitHostType, PatchGitHostConnectionRequest } from '@core/models';
import { knownGitHostType, repositoryHost } from '@shared/git/git-host';
import { fieldChecks, getUrlOriginOrRawText, isIpNetwork, splitLines } from '@shared/forms';
import { slugify } from '@shared/text';

export interface GitHostConnectionFormValue {
  git_host_type: GitHostType;
  base_url: string;
  access_token: string;
  name: string | null;
  display_name: string;
  receives_events: boolean;
  reports_status: boolean | null;
  secret: string;
  allowed_ips: string;
  allowed_repository_hosts: string;
}

export interface GitHostConnectionFormContext {
  editing: GitHostConnectionResponse | null;
  existingNames: readonly string[];
}

export type GitHostConnectionFormErrors = Partial<
  Record<'base_url' | 'name' | 'capabilities' | 'secret' | 'allowed_ips' | 'allowed_repository_hosts', string>
>;

const NAME_PATTERN = /^[a-z0-9]([a-z0-9-]*[a-z0-9])?$/;
const HOST_NAME_PATTERN = /^(?=.{1,253}$)([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)(\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)*$/i;

export function splitAllowedRepositoryHosts(text: string): string[] {
  return text.split(/[\s,]+/).filter((host) => host.length > 0);
}

export function getInvalidHostNames(hosts: readonly string[]): string[] {
  return hosts.filter((host) => !HOST_NAME_PATTERN.test(host));
}

export function emptyGitHostConnectionForm(prefill: { git_host_type?: string | null; base_url?: string | null } = {}): GitHostConnectionFormValue {
  const base_url = prefill.base_url ? gitHostBaseUrl(prefill.base_url) : '';
  return {
    git_host_type: (prefill.git_host_type as GitHostType | null | undefined) ?? knownGitHostType(base_url) ?? 'forgejo',
    base_url,
    access_token: '',
    name: null,
    display_name: '',
    receives_events: true,
    reports_status: null,
    secret: '',
    allowed_ips: '',
    allowed_repository_hosts: '',
  };
}

export function gitHostConnectionFormFromResponse(connection: GitHostConnectionResponse): GitHostConnectionFormValue {
  return {
    git_host_type: connection.git_host_type as GitHostType,
    base_url: connection.base_url ?? '',
    access_token: '',
    name: connection.name,
    display_name: connection.display_name === connection.name ? '' : connection.display_name,
    receives_events: connection.receives_events,
    reports_status: connection.has_access_token ? connection.reports_status : null,
    secret: '',
    allowed_ips: connection.allowed_ips.join('\n'),
    allowed_repository_hosts: (connection.allowed_repository_hosts ?? []).join('\n'),
  };
}

export function gitHostBaseUrl(text: string): string {
  const value = text.trim();
  if (!value) return '';
  const host = repositoryHost(value);
  if (!host) return value;
  try {
    const url = new URL(value);
    const segments = url.pathname.split('/').filter(Boolean);
    if ((url.protocol === 'https:' || url.protocol === 'http:') && segments.length < 2) {
      return `${url.origin}${segments.length ? '/' + segments[0] : ''}`;
    }
    const port = url.protocol === 'https:' || url.protocol === 'http:' ? url.port : '';
    return `${url.protocol === 'http:' ? 'http' : 'https'}://${host}${port ? ':' + port : ''}`;
  } catch {
    return `https://${host}`;
  }
}

export function gitHostConnectionNameFromHost(baseUrl: string, existingNames: readonly string[]): string {
  const host = repositoryHost(baseUrl);
  if (!host) return '';
  const labels = host.split('.');
  const base = slugify((labels.length > 1 ? labels.slice(0, -1) : labels).join('-')) || 'git-host';
  let name = base;
  for (let suffix = 2; existingNames.includes(name); suffix++) name = `${base}-${suffix}`;
  return name;
}

export function effectiveConnectionName(form: GitHostConnectionFormValue, context: GitHostConnectionFormContext): string {
  return form.name ?? gitHostConnectionNameFromHost(form.base_url, context.existingNames);
}

export function savingEditWithoutNewAccessTokenDeletesStoredAccessTokenRefreshTokenAndWebhookSecret(
  form: GitHostConnectionFormValue,
  context: GitHostConnectionFormContext,
): boolean {
  const editing = context.editing;
  if (!editing || form.access_token.trim()) return false;
  return form.git_host_type !== editing.git_host_type || getUrlOriginOrRawText(gitHostBaseUrl(form.base_url)) !== getUrlOriginOrRawText(editing.base_url ?? '');
}

export function storedAccessTokenRemainsAfterSave(form: GitHostConnectionFormValue, context: GitHostConnectionFormContext): boolean {
  return !!context.editing?.has_access_token && !savingEditWithoutNewAccessTokenDeletesStoredAccessTokenRefreshTokenAndWebhookSecret(form, context);
}

export function accessTokenPresentAfterSave(form: GitHostConnectionFormValue, context: GitHostConnectionFormContext): boolean {
  return !!form.access_token.trim() || storedAccessTokenRemainsAfterSave(form, context);
}

export function effectiveReportsStatus(form: GitHostConnectionFormValue, context: GitHostConnectionFormContext): boolean {
  return accessTokenPresentAfterSave(form, context) && (form.reports_status ?? true);
}

export function hasNonDefaultAdvancedSettings(form: GitHostConnectionFormValue, context: GitHostConnectionFormContext): boolean {
  return (
    !!form.display_name.trim() ||
    !form.receives_events ||
    (accessTokenPresentAfterSave(form, context) && form.reports_status === false) ||
    !!form.secret.trim() ||
    !!form.allowed_ips.trim() ||
    !!form.allowed_repository_hosts.trim()
  );
}

export function gitHostConnectionFormErrors(form: GitHostConnectionFormValue, context: GitHostConnectionFormContext): GitHostConnectionFormErrors {
  const errors: GitHostConnectionFormErrors = {};
  const baseUrl = form.base_url.trim();
  if (!baseUrl) errors.base_url = 'Enter the Host URL.';
  else {
    const urlError = fieldChecks.httpUrl(gitHostBaseUrl(baseUrl));
    if (urlError) errors.base_url = urlError;
  }

  const name = effectiveConnectionName(form, context).trim();
  if (!name) errors.name = 'Enter a name.';
  else if (!NAME_PATTERN.test(name)) errors.name = "Only lowercase letters, numbers and dashes are valid. A dash can't be first or last.";
  else if (context.existingNames.some((existing) => existing === name && existing !== context.editing?.name)) {
    errors.name = "This owner can't have two connections with the same name.";
  }

  if (!form.receives_events && !effectiveReportsStatus(form, context)) {
    errors.capabilities = accessTokenPresentAfterSave(form, context)
      ? 'Turn on receiving events or reporting status.'
      : 'Turn on receiving events, or enter an access token to report status.';
  }

  const editing = context.editing;
  if (editing && form.receives_events && !editing.has_secret && !form.secret.trim()) {
    errors.secret = 'Enter or generate a Webhook secret to receive events.';
  }

  const invalidIps = splitLines(form.allowed_ips).filter((entry) => !isIpNetwork(entry));
  if (invalidIps.length > 0) errors.allowed_ips = 'Not an IP address or CIDR range: ' + invalidIps.join(', ');
  const invalidHosts = getInvalidHostNames(splitAllowedRepositoryHosts(form.allowed_repository_hosts));
  if (invalidHosts.length > 0) errors.allowed_repository_hosts = 'Not a hostname: ' + invalidHosts.join(', ');
  return errors;
}

export function createGitHostConnectionRequest(form: GitHostConnectionFormValue, context: GitHostConnectionFormContext): CreateGitHostConnectionRequest {
  const body: CreateGitHostConnectionRequest = {
    name: effectiveConnectionName(form, context).trim(),
    git_host_type: form.git_host_type,
    base_url: gitHostBaseUrl(form.base_url),
    receives_events: form.receives_events,
    reports_status: effectiveReportsStatus(form, context),
  };
  if (form.display_name.trim()) body.display_name = form.display_name.trim();
  if (form.access_token.trim()) body.access_token = form.access_token.trim();
  if (form.receives_events && form.secret.trim()) body.secret = form.secret.trim();
  if (form.receives_events) body.allowed_ips = splitLines(form.allowed_ips);
  const allowedRepositoryHosts = splitAllowedRepositoryHosts(form.allowed_repository_hosts);
  if (allowedRepositoryHosts.length > 0) body.allowed_repository_hosts = allowedRepositoryHosts;
  return body;
}

export function patchGitHostConnectionRequest(
  form: GitHostConnectionFormValue,
  target: GitHostConnectionResponse,
  context: GitHostConnectionFormContext,
): PatchGitHostConnectionRequest {
  const body: PatchGitHostConnectionRequest = {};
  const name = effectiveConnectionName(form, context).trim();
  if (name !== target.name) body.name = name;
  const displayName = form.display_name.trim() || name;
  if (displayName !== target.display_name) body.display_name = displayName;
  if (form.git_host_type !== target.git_host_type) body.git_host_type = form.git_host_type;
  const baseUrl = gitHostBaseUrl(form.base_url);
  if (baseUrl !== (target.base_url ?? '')) body.base_url = baseUrl;
  const allowedRepositoryHosts = splitAllowedRepositoryHosts(form.allowed_repository_hosts);
  if (allowedRepositoryHosts.join('\n') !== (target.allowed_repository_hosts ?? []).join('\n')) body.allowed_repository_hosts = allowedRepositoryHosts;
  if (form.access_token.trim()) body.access_token = form.access_token.trim();
  if (form.secret.trim()) body.secret = form.secret.trim();
  const allowed = splitLines(form.allowed_ips);
  if (allowed.join('\n') !== target.allowed_ips.join('\n')) body.allowed_ips = allowed;
  if (form.receives_events !== target.receives_events) body.receives_events = form.receives_events;
  const reportsStatus = effectiveReportsStatus(form, context);
  if (reportsStatus !== target.reports_status) body.reports_status = reportsStatus;
  return body;
}
