/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

const SCP_ADDRESS = /^[^@/\s]+@([^:/\s]+):(.+)$/;

function schemeHostAndPath(repository: string): { scheme: 'http' | 'https'; host: string; path: string } | null {
  const scp = SCP_ADDRESS.exec(repository);
  if (scp) return { scheme: 'https', host: scp[1], path: scp[2] };

  try {
    const url = new URL(repository.replace(/^git\+/, ''));
    if (!/^(https?|ssh):$/.test(url.protocol) || !url.hostname) return null;
    return {
      scheme: url.protocol === 'http:' ? 'http' : 'https',
      host: url.protocol === 'ssh:' ? url.hostname : url.host,
      path: url.pathname,
    };
  } catch {
    return null;
  }
}

export function splitRepository(repository: string): { cloneUrl: string; flakeDir: string | null } {
  const queryStart = repository.indexOf('?');
  if (queryStart < 0) return { cloneUrl: repository, flakeDir: null };
  const dir = repository.slice(queryStart + 1).split('&')
    .map((pair) => pair.split('='))
    .find(([key]) => key === 'dir')?.slice(1).join('=');
  return { cloneUrl: repository.slice(0, queryStart), flakeDir: dir || null };
}

export function repositoryWebUrl(repository: string): string | null {
  const { cloneUrl } = splitRepository(repository);
  const parts = schemeHostAndPath(cloneUrl);
  if (!parts) return null;
  const path = parts.path.replace(/^\/+/, '').replace(/\/+$/, '').replace(/\.git$/, '');
  return `${parts.scheme}://${parts.host}/${path}`;
}

export function commitWebUrl(repository: string, commit: string | null | undefined): string | null {
  const web = commit ? repositoryWebUrl(repository) : null;
  return web && `${web}/commit/${commit}`;
}
