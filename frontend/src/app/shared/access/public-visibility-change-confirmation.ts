/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { inject } from '@angular/core';
import { Observable } from 'rxjs';
import type { CacheResponse, CacheSubscriptionItem, ProjectResponse, UpstreamCacheItem } from '@core/models';
import { ConfirmService } from '@shared/confirm';

type VisibilityPlace = 'project' | 'cache';

export interface SaveSettingsWithPrivateToPublicConfirmationInput<T> {
  kind: VisibilityPlace;
  target: string;
  becomesPublic: boolean;
  save: () => Observable<T>;
}

const PUBLIC_CONSEQUENCE: Record<VisibilityPlace, string> = {
  project: "Everyone can view its builds, tasks and logs, even visitors who aren't signed in.",
  cache: "Anyone can download its store paths, even visitors who aren't signed in.",
};

export function exposesOutputsPublicly(
  project: Pick<ProjectResponse, 'public'> | null | undefined,
  cache: Pick<CacheSubscriptionItem, 'public' | 'sign_outputs'>,
): boolean {
  return project?.public === false && cache.public && cache.sign_outputs;
}

export function getPublicPullThroughUpstreamEntries<T extends Pick<UpstreamCacheItem, 'kind' | 'active' | 'mode' | 'credential_scheme'>>(
  cache: Pick<CacheResponse, 'public' | 'active' | 'pull_through'> | null | undefined,
  upstreamCaches: T[],
): T[] {
  if (!cache?.public || !cache.active || !cache.pull_through) return [];
  return upstreamCaches.filter((u) => u.kind === 'http' && u.active && u.mode !== 'WriteOnly' && !!u.credential_scheme);
}

export function injectSaveSettingsWithPrivateToPublicConfirmation(): <T>(
  change: SaveSettingsWithPrivateToPublicConfirmationInput<T>,
) => Observable<T> {
  const confirm = inject(ConfirmService);
  return <T>(change: SaveSettingsWithPrivateToPublicConfirmationInput<T>): Observable<T> => {
    if (!change.becomesPublic) return change.save();
    return confirm.confirm({
      title: `Make ${change.kind} public`,
      target: change.target,
      consequence: PUBLIC_CONSEQUENCE[change.kind],
      confirmLabel: 'Make public',
      failure: "Couldn't save settings",
      severity: 'primary',
      action: change.save,
    });
  };
}
