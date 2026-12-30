/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, Signal, computed, inject, input, signal } from '@angular/core';
import { toObservable, toSignal } from '@angular/core/rxjs-interop';
import { FormsModule } from '@angular/forms';
import { Observable, catchError, map, of, startWith, switchMap } from 'rxjs';
import type { EntryPointSummary, EvaluationSummary } from '@core/models';
import { SbomApiService } from '@core/services/sbom-api.service';
import { TasksService } from '@core/services/tasks.service';
import { FormFieldComponent, LoadStateComponent, SelectComponent } from '@gradient/ui/ui';
import { hasBuildOutput } from '@shared/evaluation';
import { builtFromLabel } from '@shared/releases';
import { SearchablePackageChecklistComponent } from '../searchable-package-checklist.component';

interface Loaded<T> {
  value?: T;
  error?: unknown;
}

function loadLatest<K, T>(key: () => K | null, load: (key: K) => Observable<T>): { state: Signal<Loaded<T>>; retry: () => void } {
  const attempt = signal(0);
  const request = computed(() => ({ key: key(), attempt: attempt() }), {
    equal: (before, after) => before.key === after.key && before.attempt === after.attempt,
  });
  const state = toSignal(
    toObservable(request).pipe(
      switchMap(({ key: current }) => current === null ? of<Loaded<T>>({}) : load(current).pipe(
        map((value): Loaded<T> => ({ value })),
        catchError((error: unknown) => of<Loaded<T>>({ error })),
        startWith<Loaded<T>>({}),
      )),
    ),
    { initialValue: {} },
  );
  return { state, retry: () => attempt.update((count) => count + 1) };
}

function isPackageBuilt({ builds }: EvaluationSummary): boolean {
  return builds.completed + builds.substituted > 0;
}

@Component({
  selector: 'app-release-build-picker',
  standalone: true,
  imports: [FormsModule, FormFieldComponent, LoadStateComponent, SelectComponent, SearchablePackageChecklistComponent],
  templateUrl: './release-build-picker.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class ReleaseBuildPickerComponent {
  private sbom = inject(SbomApiService);
  private tasks = inject(TasksService);

  project = input.required<string>();
  task = input.required<string>();
  openedEvaluation = input<string | null>(null);
  mainBranch = input<string | null | undefined>(null);
  preferredPackages = input<readonly string[]>([]);

  protected evaluations = loadLatest(
    () => `${this.project()}/${this.task()}/${this.openedEvaluation() ?? ''}`,
    () => this.loadEvaluations(this.openedEvaluation()),
  );
  protected chosenEvaluation = signal<string | null>(null);
  protected options = computed(() => (this.evaluations.state().value ?? []).map((evaluation) => ({
    label: builtFromLabel(evaluation),
    value: evaluation.id,
  })));
  readonly evaluation = computed<EvaluationSummary | null>(() => {
    const list = this.evaluations.state().value ?? [];
    const wanted = this.chosenEvaluation() ?? this.openedEvaluation();
    const found = list.find(({ id }) => id === wanted);
    if (found) return found;
    const branch = this.mainBranch();
    if (branch === undefined) return null;
    const built = list.filter(isPackageBuilt);
    return built.find(({ git_ref }) => branch && git_ref === branch) ?? built[0] ?? list[0] ?? null;
  });
  readonly hasNoEvaluation = computed(() => this.evaluations.state().value?.length === 0);

  protected packages = loadLatest(
    () => this.evaluation()?.id ?? null,
    (evaluation) => this.sbom.loadAllEntryPoints(this.project(), this.task(), evaluation),
  );
  readonly packagesSettled = computed(() => {
    const { value, error } = this.packages.state();
    return !!value || !!error;
  });
  protected rows = computed(() => (this.packages.state().value ?? []).map((entryPoint) => ({
    name: entryPoint.eval,
    unavailable: hasBuildOutput(entryPoint.build_status) ? undefined : 'Not built',
  })));
  private preferredKey = computed(() => JSON.stringify(this.preferredPackages()));
  private touched = signal<{ names: string[]; preferredKey: string; evaluation?: string } | null>(null);
  private hasPackageSelectionChanged = computed(() => this.touched()?.preferredKey === this.preferredKey());
  readonly isTouched = computed(() => this.hasPackageSelectionChanged() || this.chosenEvaluation() !== null);
  readonly selected = computed<string[]>(() => {
    const available = this.rows().filter(({ unavailable }) => !unavailable).map(({ name }) => name);
    const touched = this.hasPackageSelectionChanged() ? this.touched() : null;
    const wanted = touched?.names ?? this.preferredPackages();
    const ticked = available.filter((name) => wanted.includes(name));
    if (ticked.length || touched?.evaluation === this.evaluation()?.id) return ticked;
    return this.rows().length === 1 ? available : [];
  });
  readonly selectedEntryPoints = computed<EntryPointSummary[]>(() => {
    const ticked = this.selected();
    return (this.packages.state().value ?? []).filter((entryPoint) => ticked.includes(entryPoint.eval));
  });

  protected select(names: string[]): void {
    this.touched.set({ names, preferredKey: this.preferredKey(), evaluation: this.evaluation()?.id });
  }

  private loadEvaluations(opened: string | null): Observable<EvaluationSummary[]> {
    return this.sbom.listFinishedReleaseReadyEvaluations(this.project(), this.task()).pipe(
      switchMap((list) => !opened || list.some(({ id }) => id === opened)
        ? of(list)
        : this.tasks.getEvaluationsByIds(this.project(), this.task(), [opened]).pipe(
            map((found) => [...found, ...list]),
            catchError(() => of(list)),
          )),
    );
  }
}
