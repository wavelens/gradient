/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { environment } from '@environments/environment';

type PathValue = string | number | boolean;

export class InvalidApiPathError extends Error {
  constructor(path: string) {
    super(`Invalid API path: ${path}`);
    this.name = 'InvalidApiPathError';
  }
}

export class ApiPath {
  constructor(private readonly path: string) {
    const segments = path.split('?', 1)[0].split('/');
    if (path.includes('#') || segments.some((segment) => ['', '.', '..'].includes(segment))) {
      throw new InvalidApiPathError(path);
    }
  }

  toString(): string {
    return this.path;
  }
}

export function apiPath(literals: TemplateStringsArray, ...values: (PathValue | ApiPath)[]): ApiPath {
  const encoded = values.map((value) => (value instanceof ApiPath ? String(value) : encodeURIComponent(value)));
  return new ApiPath(String.raw({ raw: literals }, ...encoded));
}

export function socketUrl(path: ApiPath): string {
  const proto = location.protocol === 'https:' ? 'wss' : 'ws';
  return `${proto}://${location.host}${environment.apiUrl}/${path}`;
}

export function appendQueryParams(path: ApiPath, params: Record<string, PathValue | null | undefined>): ApiPath {
  const query = Object.entries(params)
    .filter((param): param is [string, PathValue] => param[1] !== undefined && param[1] !== null)
    .map(([name, value]) => `${name}=${encodeURIComponent(value)}`)
    .join('&');
  if (!query) return path;
  return new ApiPath(`${path}${String(path).includes('?') ? '&' : '?'}${query}`);
}
