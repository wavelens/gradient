/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, computed, effect, inject, input, signal, untracked } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { Subject, catchError, map, of, switchMap } from 'rxjs';
import type { AnswerGroup, ReleaseSbomResponse } from '@core/models';
import { apiErrorMessage } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ButtonComponent, DialogComponent, EmptyStateComponent, LoadStateComponent, type MenuItem } from '@gradient/ui/ui';
import { ServerTimestampToLocalDateTimePipe } from '@shared/text';
import { describeAnswer, getPlainPackageName } from '../answer-package-descriptions';
import { getSavedAnswerScopeText } from '../answer-scope';
import { type ReleaseAnswerContext, undoErrorText } from '../release-answer-context';
import { mergeAnswerGroups, summarizeAnswerRow } from './answer-group-texts';

const groupsPerRequest = 200;

@Component({
  selector: 'app-answer-history-dialog',
  imports: [ButtonComponent, DialogComponent, EmptyStateComponent, LoadStateComponent, ServerTimestampToLocalDateTimePipe],
  templateUrl: './answer-history-dialog.component.html',
  styleUrl: './answer-history-dialog.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class AnswerHistoryDialog {
  private readonly api = inject(SbomApiService);
  private readonly notify = inject(NotifyService);
  private readonly destroyRef = inject(DestroyRef);

  readonly context = input.required<ReleaseAnswerContext>();
  readonly page = input.required<ReleaseSbomResponse>();

  protected readonly visible = signal(false);
  protected readonly error = signal<string | null>(null);
  protected readonly loadError = signal<unknown>(null);
  protected readonly undoing = signal<string | null>(null);
  protected readonly loadingOlder = signal(false);
  protected readonly hasOlder = signal(false);
  protected readonly opened = signal<ReadonlySet<string>>(new Set());
  private readonly groups = signal<AnswerGroup[] | null>(null);
  private readonly reload = new Subject<void>();

  readonly changeMenuEntries = computed<MenuItem[]>(() => {
    const groups = this.groups() ?? [];
    if (!groups.length && !this.loadError()) return [];
    const count = groups.filter(({ undone_at: undoneAt }) => !undoneAt).length;
    return [{ label: count ? `Changes (${count}${this.hasOlder() ? '+' : ''})` : 'Changes', icon: 'history', command: () => this.open() }];
  });
  protected readonly rows = computed(() => {
    const { nameOf } = this.context();
    return (this.groups() ?? []).map((group) => ({ group, ...summarizeAnswerRow(group, nameOf), scope: getSavedAnswerScopeText(group) }));
  });
  protected readonly loaded = computed(() => this.groups() !== null);

  constructor() {
    this.reload.pipe(
      switchMap(() => this.api.listAnswerGroupsBefore(this.context().release).pipe(
        map((groups) => ({ groups, error: null as unknown })),
        catchError((error: unknown) => of({ groups: null, error })),
      )),
      takeUntilDestroyed(),
    ).subscribe(({ groups, error }) => {
      this.loadError.set(error);
      if (!groups) return;
      const merged = mergeAnswerGroups(groups, this.groups() ?? []);
      this.hasOlder.update((hasOlder) => groups.length >= groupsPerRequest && (merged.length === groups.length || hasOlder));
      this.groups.set(merged);
    });
    effect(() => {
      this.page();
      untracked(() => this.load());
    });
  }

  protected load(): void {
    this.reload.next();
  }

  private open(): void {
    this.error.set(null);
    this.visible.set(true);
  }

  protected loadOlder(): void {
    const before = this.groups()?.at(-1)?.answer_group_id;
    if (this.loadingOlder() || !before) return;
    this.loadingOlder.set(true);
    this.api.listAnswerGroupsBefore(this.context().release, before).pipe(takeUntilDestroyed(this.destroyRef)).subscribe({
      next: (older) => {
        this.loadingOlder.set(false);
        this.groups.update((groups) => [...(groups ?? []), ...older]);
        this.hasOlder.set(older.length >= groupsPerRequest);
      },
      error: (error: unknown) => {
        this.loadingOlder.set(false);
        this.error.set(apiErrorMessage(error, 'Failed to load the changes'));
      },
    });
  }

  protected undo(undone: AnswerGroup): void {
    const { answer_group_id: id } = undone;
    if (this.undoing()) return;
    this.undoing.set(id);
    this.error.set(null);
    this.context().undoSavedAnswersAfterSave(undone).subscribe({
      next: () => {
        this.undoing.set(null);
        const undoneAt = new Date().toISOString();
        this.groups.update((groups) => groups && groups.map((group) => (group.answer_group_id === id ? { ...group, undone_at: undoneAt } : group)));
        this.notify.success('Undone');
      },
      error: (error: unknown) => {
        if (this.destroyRef.destroyed) return this.notify.failure('Failed to undo the answer', error);
        this.undoing.set(null);
        this.error.set(undoErrorText(error));
        this.load();
      },
    });
  }

  protected toggle(id: string, event: Event): void {
    const isOpen = (event.target as HTMLDetailsElement).open;
    this.opened.update((opened) => {
      const next = new Set(opened);
      if (isOpen) next.add(id);
      else next.delete(id);
      return next;
    });
  }

  protected listAnswers({ answers }: AnswerGroup): { name: string; text: string; reason: string | null }[] {
    const { nameOf } = this.context();
    return answers.map((answer) => ({ name: getPlainPackageName(nameOf(answer.package)), text: describeAnswer(answer), reason: answer.reason ?? null }));
  }
}
