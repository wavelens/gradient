/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import {
  ChangeDetectionStrategy, Component, DestroyRef, ElementRef, Injector, afterNextRender, afterRenderEffect, booleanAttribute, computed, inject, input, model, output, signal,
  viewChildren,
} from '@angular/core';
import type { OpenQuestion } from '@core/models';
import { LabelHelpComponent } from '@shared/ui';
import { ButtonComponent, IconComponent, mediaQuerySignal } from '@gradient/ui/ui';
import { maxAnswersPerRequest, questionsForAcceptRequest } from '../package-question-step/question-draft';
import { type OpenQuestionGroup, type OpenQuestionGroupKind, getQuestionKey, multiPackageAnswerKinds, questionRowSecondLine, removeCollapsedKind } from './open-sbom-questions-by-kind';
import { type VisibleRowRange, getRowHeight, getVisibleRowRange, visibleRowCount } from './visible-row-range';

const phoneRowCountBeforeShowAll = 4;

@Component({
  selector: 'app-open-question-list',
  imports: [ButtonComponent, IconComponent, LabelHelpComponent],
  templateUrl: './open-question-list.component.html',
  styleUrl: './open-question-list.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
  host: { '[style.--row-height.px]': 'rowHeight()' },
})
export class OpenQuestionListComponent {
  private readonly element = inject<ElementRef<HTMLElement>>(ElementRef);
  private readonly injector = inject(Injector);

  readonly groups = input.required<OpenQuestionGroup[]>();
  readonly nameOf = input.required<(id: string) => string>();
  readonly versionOf = input.required<(id: string) => string>();
  readonly shownKeys = input<readonly string[]>([]);
  readonly canEdit = input(false, { transform: booleanAttribute });
  readonly groupsWithLookupPackages = input<ReadonlySet<OpenQuestionGroupKind>>(new Set());
  readonly lookingUp = input(false, { transform: booleanAttribute });
  readonly withoutLicense = input('');
  readonly packagesWithoutCreator = input('');
  readonly licenseLookupOutageText = input('');
  readonly readAgainKeys = input<ReadonlySet<string>>(new Set());
  readonly selected = model<ReadonlySet<string>>(new Set());
  readonly collapsedGroupKinds = model<ReadonlySet<OpenQuestionGroupKind>>(new Set());
  readonly pick = output<OpenQuestion>();
  readonly acceptSuggestions = output<OpenQuestionGroupKind>();
  readonly answerSelected = output<OpenQuestionGroupKind>();
  readonly lookUp = output<void>();

  private readonly lists = viewChildren<ElementRef<HTMLElement>>('list');
  private readonly isNarrowScreen = mediaQuerySignal('(max-width: 767px)');
  private readonly expandedGroupKinds = signal<ReadonlySet<OpenQuestionGroupKind>>(new Set());
  private readonly ranges = signal<ReadonlyMap<string, VisibleRowRange>>(new Map());
  private readonly focusedKey = signal<string | null>(null);
  private lastToggledKey: string | null = null;

  private readonly packageNamesMissingDatabaseValue = computed<Partial<Record<OpenQuestionGroupKind, string>>>(() => ({
    missing_license: this.withoutLicense() && `No license found for ${this.withoutLicense()}`,
    missing_creator: this.packagesWithoutCreator() && `No creator found for ${this.packagesWithoutCreator()}`,
  }));
  readonly allGroupsCollapsed = computed(() => this.groups().every(({ kind }) => this.collapsedGroupKinds().has(kind)));
  protected readonly rowHeight = signal(getRowHeight());
  protected readonly sections = computed(() =>
    this.groups().map(({ kind, heading, questions }) => {
      const rowHeight = this.rowHeight();
      const isCollapsed = this.collapsedGroupKinds().has(kind);
      const rowCount = this.countVisibleRows(kind, questions.length);
      const range = this.ranges().get(kind) ?? getVisibleRowRange(0, 0, rowCount, rowHeight);
      const end = Math.min(range.end, rowCount);
      const start = Math.min(range.start, end);
      const keys = questions.map(getQuestionKey);
      const renderedQuestionPositions = Array.from({ length: end - start }, (_, index) => start + index);
      const focused = keys.indexOf(this.focusedKey() ?? '');
      if (focused >= 0 && focused < start) renderedQuestionPositions.unshift(focused);
      if (focused >= end && focused < rowCount) renderedQuestionPositions.push(focused);
      const selected = keys.filter((key) => this.selected().has(key)).length;
      return {
        kind,
        heading,
        count: questions.length,
        isCollapsed,
        containsOpenQuestion: isCollapsed && keys.includes(this.shownKeys()[0]),
        isCollapsedOnPhone: !isCollapsed && rowCount < questions.length,
        selected,
        allSelected: selected === questions.length,
        answerDisabledReason: selected > maxAnswersPerRequest ? `Select at most ${maxAnswersPerRequest} questions` : null,
        canSelect: this.canEdit() && questions.length > 1 && multiPackageAnswerKinds.has(kind),
        suggestions: this.canEdit() && multiPackageAnswerKinds.has(kind) ? questionsForAcceptRequest(questions).length : 0,
        canLookUp: this.groupsWithLookupPackages().has(kind),
        packageNamesMissingDatabaseValue: this.packageNamesMissingDatabaseValue()[kind],
        above: (renderedQuestionPositions[0] ?? 0) * rowHeight,
        below: (rowCount - 1 - (renderedQuestionPositions.at(-1) ?? -1)) * rowHeight,
        rows: renderedQuestionPositions.map((position, index) => ({
          question: questions[position],
          key: keys[position],
          secondLine: [this.readAgainKeys().has(keys[position]) ? 'Being read again' : questionRowSecondLine(questions[position]), this.versionOf()(questions[position].package)].filter(Boolean).join(' · '),
          place: position + 1,
          skippedRowHeightAbove: index ? (position - renderedQuestionPositions[index - 1] - 1) * rowHeight : 0,
        })),
      };
    }),
  );

  protected readonly expandedLookupGroupKind = computed(() => this.sections().find(({ canLookUp, isCollapsed }) => canLookUp && !isCollapsed)?.kind);

  protected readonly tabStop = computed(() => {
    const keys = this.sections().flatMap(({ rows }) => rows.map(({ key }) => key));
    return [this.focusedKey(), this.shownKeys()[0], keys[0]].find((key) => key && keys.includes(key));
  });

  constructor() {
    afterRenderEffect(() => {
      this.sections();
      this.updateRanges();
    });
    const update = () => this.updateRanges();
    const events = ['scroll', 'resize'] as const;
    for (const event of events) window.addEventListener(event, update, { capture: true, passive: true });
    inject(DestroyRef).onDestroy(() => {
      for (const event of events) window.removeEventListener(event, update, { capture: true });
    });
  }

  focusRow(key: string): void {
    const group = this.expandGroupOf(key);
    if (group && group.questions.findIndex((question) => getQuestionKey(question) === key) >= this.countVisibleRows(group.kind, group.questions.length)) {
      this.expandedGroupKinds.update((kinds) => new Set([...kinds, group.kind]));
    }
    this.focusedKey.set(key);
    afterNextRender(
      () => [...this.element.nativeElement.querySelectorAll<HTMLElement>('li button')].find(({ dataset }) => dataset['key'] === key)?.focus(),
      { injector: this.injector },
    );
  }

  toggleAllGroups(): void {
    this.collapsedGroupKinds.set(new Set(this.allGroupsCollapsed() ? [] : this.groups().map(({ kind }) => kind)));
  }

  protected toggleGroupRows(kind: OpenQuestionGroupKind, event: Event): void {
    const heading = event.currentTarget as HTMLElement;
    this.collapsedGroupKinds.update((kinds) => kinds.has(kind) ? removeCollapsedKind(kinds, kind) : new Set([...kinds, kind]));
    afterNextRender(() => heading.scrollIntoView({ block: 'nearest' }), { injector: this.injector });
  }

  protected showAllGroupRows(kind: OpenQuestionGroupKind): void {
    this.focusRow(this.keysOf(kind)[phoneRowCountBeforeShowAll]);
  }

  protected openRow(question: OpenQuestion, key: string): void {
    this.focusedKey.set(key);
    this.pick.emit(question);
  }

  protected moveFocus(event: Event, key: string, step: 1 | -1): void {
    const keys = this.groups().filter(({ kind }) => !this.collapsedGroupKinds().has(kind)).flatMap(({ questions }) => questions.map(getQuestionKey));
    const next = keys[keys.indexOf(key) + step];
    event.preventDefault();
    if (next) this.focusRow(next);
  }

  protected toggle(kind: OpenQuestionGroupKind, key: string, isSelected: boolean, isRange: boolean): void {
    const keys = this.keysOf(kind);
    const position = keys.indexOf(key);
    const lastPosition = isRange ? keys.indexOf(this.lastToggledKey ?? '') : -1;
    const otherEnd = lastPosition < 0 ? position : lastPosition;
    const toggled = new Set(keys.slice(Math.min(position, otherEnd), Math.max(position, otherEnd) + 1));
    const selected = keys.filter((other) => (toggled.has(other) ? isSelected : this.selected().has(other)));
    this.lastToggledKey = key;
    this.selected.set(new Set(selected));
  }

  protected toggleRangeFromKeyboard(kind: OpenQuestionGroupKind, key: string, event: Event): void {
    event.preventDefault();
    this.toggle(kind, key, !this.selected().has(key), true);
  }

  protected toggleAll(kind: OpenQuestionGroupKind, isSelected: boolean): void {
    this.selected.set(new Set(isSelected ? this.keysOf(kind) : []));
  }

  protected isChecked(event: Event): boolean {
    return (event.target as HTMLInputElement).checked;
  }

  private expandGroupOf(key: string | undefined): OpenQuestionGroup | undefined {
    const group = this.groups().find(({ questions }) => questions.some((question) => getQuestionKey(question) === key));
    this.collapsedGroupKinds.update((kinds) => removeCollapsedKind(kinds, group?.kind));
    return group;
  }

  private countVisibleRows(kind: OpenQuestionGroupKind, rows: number): number {
    if (this.collapsedGroupKinds().has(kind)) return 0;
    return this.isNarrowScreen() && !this.expandedGroupKinds().has(kind) ? visibleRowCount(rows, phoneRowCountBeforeShowAll) : rows;
  }

  private keysOf(kind: OpenQuestionGroupKind): string[] {
    return this.groups().find((group) => group.kind === kind)?.questions.map(getQuestionKey) ?? [];
  }

  private updateRanges(): void {
    const rowHeight = getRowHeight();
    this.rowHeight.set(rowHeight);
    const area = this.element.nativeElement.getBoundingClientRect();
    const top = Math.max(area.top, 0);
    const bottom = Math.max(top, Math.min(area.bottom, window.innerHeight));
    const counts = new Map(this.groups().map(({ kind, questions }) => [kind as string, this.countVisibleRows(kind, questions.length)]));
    const ranges = new Map(this.lists().map(({ nativeElement: list }) => {
      const kind = list.dataset['kind']!;
      const start = list.getBoundingClientRect().top;
      list.style.setProperty('--sticky-heading-height', `${list.parentElement!.querySelector('header')!.offsetHeight}px`);
      return [kind, getVisibleRowRange(top - start, bottom - start, counts.get(kind) ?? 0, rowHeight)] as const;
    }));
    if (JSON.stringify([...ranges]) !== JSON.stringify([...this.ranges()])) this.ranges.set(ranges);
  }
}
