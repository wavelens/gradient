/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Signal, computed, inject, signal } from '@angular/core';
import { takeUntilDestroyed, toObservable } from '@angular/core/rxjs-interop';
import { catchError, debounce, fromEvent, map, merge, of, switchMap, timer } from 'rxjs';
import type { TagBuildsResponse, TaskDetailsResponse } from '@core/models';
import { SbomApiService } from '@core/services/sbom-api.service';

const typingPauseMilliseconds = 300;

export interface TagBuildCheck {
  project: string;
  task: string;
  patterns: readonly string[];
}

export interface TaskTriggerAccess {
  canManageTriggers: boolean;
  canEditTask: boolean;
  managed: boolean;
}

export function buildTaskTriggerAccess(task: Pick<TaskDetailsResponse, 'permissions' | 'managed'> | undefined): TaskTriggerAccess {
  return {
    canManageTriggers: task?.permissions.includes('manageTriggers') ?? false,
    canEditTask: task?.permissions.includes('editTask') ?? false,
    managed: task?.managed ?? false,
  };
}

export function injectTagBuilds(read: () => TagBuildCheck | null): Signal<TagBuildsResponse | null | undefined> {
  const sbom = inject(SbomApiService);
  const answer = signal<TagBuildsResponse | null | undefined>(undefined);
  const check = computed(read, { equal: (before, after) => JSON.stringify(before) === JSON.stringify(after) });
  merge(
    toObservable(check).pipe(debounce(() => timer(answer() === undefined ? 0 : typingPauseMilliseconds))),
    fromEvent(window, 'focus').pipe(map(() => check())),
  ).pipe(
    switchMap((current) => current
      ? sbom.getTagBuilds(current.project, current.task, current.patterns).pipe(catchError(() => of(answer() ?? null)))
      : of(undefined)),
    takeUntilDestroyed(),
  ).subscribe((builds) => answer.set(builds));
  return answer.asReadonly();
}
