/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { safeInAppPathOrNull } from '@shared/routing';

const GITHUB_APP_INSTALL_RETURN_URL_SESSION_STORAGE_KEY = 'gradient.github-app-install-return-url';

export function saveGitHubAppInstallReturnUrlToSessionStorage(url: string): void {
  try {
    sessionStorage.setItem(GITHUB_APP_INSTALL_RETURN_URL_SESSION_STORAGE_KEY, url);
  } catch {
    return;
  }
}

export function takeStoredReturnUrl(): string | null {
  try {
    const url = sessionStorage.getItem(GITHUB_APP_INSTALL_RETURN_URL_SESSION_STORAGE_KEY);
    sessionStorage.removeItem(GITHUB_APP_INSTALL_RETURN_URL_SESSION_STORAGE_KEY);
    return safeInAppPathOrNull(url);
  } catch {
    return null;
  }
}
