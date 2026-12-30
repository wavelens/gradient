/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, computed, input, model, output, signal } from '@angular/core';
import type { OpenQuestion } from '@core/models';
import { LabelHelpComponent } from '@shared/ui';
import { ButtonComponent, DialogComponent, SubmitDirective } from '@gradient/ui/ui';
import { canAcceptFirstAnswer, defaultAnswerWithSource, questionsForAcceptRequest } from '../package-question-step/question-draft';
import { type OpenQuestionGroup, getQuestionKey, groupAnswerNouns, shortenFilePathForRow } from './open-sbom-questions-by-kind';

@Component({
  selector: 'app-group-suggestions-dialog',
  imports: [ButtonComponent, DialogComponent, LabelHelpComponent, SubmitDirective],
  template: `
    <gr-dialog #dialog [header]="header()" width="640px"
               [(visible)]="visible" [error]="error()" [busy]="saving()">
      @if (questionsNeedingOwnAnswerText(); as text) {
        <p>
          {{ text }}
          <gr-label-help doc="guides/cyber-resilience-act/#4-answer-the-questions" title="Questions without Accept" explanationText="Their suggestions differ or are missing. Answer them in the list." />
        </p>
      }
      <ul>
        @for (row of rows(); track row.key) {
          <li>
            <label>
              <input type="checkbox" [checked]="!unticked().has(row.key)" (change)="toggle(row.key)" />
              <span class="package">{{ row.name }} <span class="muted">{{ row.details }}</span></span>
              <span class="value">
                @for (line of row.packageLines; track $index) {
                  <span class="package-values">{{ line.name }} <span class="muted">{{ line.values }}</span></span>
                } @empty {
                  {{ row.answer }}
                }
                <span class="muted">{{ row.foundIn }}</span>
              </span>
            </label>
          </li>
        }
      </ul>
      <div grDialogFooter>
        <button grButton type="button" label="Cancel" severity="secondary" [disabled]="saving()" (click)="dialog.close()"></button>
        <button grButton type="button" icon="check" [label]="'Accept ' + ticked().length" [disabled]="!ticked().length" [loading]="saving()" (grSubmit)="accept.emit(ticked())"></button>
      </div>
    </gr-dialog>
  `,
  styleUrl: './group-suggestions-dialog.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class GroupSuggestionsDialogComponent {
  readonly group = input.required<OpenQuestionGroup>();
  readonly nameOf = input.required<(id: string) => string>();
  readonly versionOf = input.required<(id: string) => string>();
  readonly saving = input(false, { transform: booleanAttribute });
  readonly error = input<string | null>(null);
  readonly visible = model(true);
  readonly accept = output<OpenQuestion[]>();

  protected readonly unticked = signal<ReadonlySet<string>>(new Set());
  protected readonly header = computed(() => `Accept suggested ${groupAnswerNouns[this.group().kind] ?? 'answer'}s`);
  protected readonly rows = computed(() =>
    questionsForAcceptRequest(this.group().questions).map((question) => ({
      question,
      key: getQuestionKey(question),
      name: this.nameOf()(question.package),
      details: [
        this.versionOf()(question.package),
        question.field === 'contents' && question.file ? shortenFilePathForRow(question.file, question.same_display_paths) : '',
        question.other_package_ids.length ? `in ${question.other_package_ids.length + 1} packages` : '',
      ].filter(Boolean).join(' · '),
      ...defaultAnswerWithSource(question),
    })),
  );
  protected readonly questionsNeedingOwnAnswerText = computed(() => {
    const { questions } = this.group();
    const count = questions.filter((question) => !canAcceptFirstAnswer(question)).length;
    return count ? `Own answer needed: ${count} of ${questions.length} questions` : null;
  });
  protected readonly ticked = computed(() => this.rows().filter(({ key }) => !this.unticked().has(key)).map(({ question }) => question));

  protected toggle(key: string): void {
    this.unticked.update((unticked) => {
      const others = new Set(unticked);
      if (!others.delete(key)) others.add(key);
      return others;
    });
  }
}
