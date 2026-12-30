/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import {
  ChangeDetectionStrategy, Component, DestroyRef, ElementRef, Injector, afterNextRender, afterRenderEffect, computed, inject, input, output, signal, viewChild,
} from '@angular/core';
import { ButtonComponent, IconComponent, mediaQuerySignal } from '@gradient/ui/ui';
import { StatusBadgeComponent } from '@shared/ui';
import { plural } from '@shared/text';
import { type VisibleRowRange, getRowHeight, getVisibleRowRange, visibleRowCount } from '../visible-row-range';
import type { PackageTreeRow } from './package-tree-rows';

const phoneRowCountBeforeShowAll = 20;
const indentPerLevel = 16;
const deepestIndentedLevel = 8;

@Component({
  selector: 'app-package-tree',
  imports: [ButtonComponent, IconComponent, StatusBadgeComponent],
  templateUrl: './package-tree.component.html',
  styleUrl: './package-tree.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
  host: { '[style.--row-height.px]': 'rowHeight()' },
})
export class PackageTreeComponent {
  private readonly element = inject<ElementRef<HTMLElement>>(ElementRef);
  private readonly injector = inject(Injector);

  readonly rows = input.required<PackageTreeRow[]>();
  readonly secondLineOf = input.required<(row: PackageTreeRow) => string>();
  readonly versionOf = input.required<(id: string) => string>();
  readonly selectedPackageId = input<string | null>(null);
  readonly openPackage = output<string>();
  readonly toggleRow = output<PackageTreeRow>();

  private readonly tree = viewChild.required<ElementRef<HTMLElement>>('tree');
  private readonly range = signal<VisibleRowRange>({ start: 0, end: 0 });
  private readonly focusedKey = signal<string | null>(null);
  private readonly isNarrowScreen = mediaQuerySignal('(max-width: 767px)');
  private readonly showAllRows = signal(false);

  protected readonly rowHeight = signal(getRowHeight());
  protected readonly visibleRowCount = computed(() => (this.isNarrowScreen() && !this.showAllRows() ? visibleRowCount(this.rows().length, phoneRowCountBeforeShowAll) : this.rows().length));

  protected readonly visible = computed(() => {
    const rowHeight = this.rowHeight();
    const rows = this.rows();
    const end = Math.min(this.range().end, this.visibleRowCount());
    const start = Math.min(this.range().start, end);
    const shown = rows.slice(start, end).map((row) => ({ ...row, secondLine: row.package ? [this.secondLineOf()(row), this.versionOf()(row.package.id)].filter(Boolean).join(' · ') : plural(row.childCount, 'package'), indent: Math.min(row.depth, deepestIndentedLevel) * indentPerLevel }));
    return { shown, above: start * rowHeight, below: (this.visibleRowCount() - end) * rowHeight };
  });
  protected readonly tabStop = computed(() => {
    const { shown } = this.visible();
    const focused = shown.find(({ key }) => key === this.focusedKey()) ?? shown.find((row) => row.package && row.package.id === this.selectedPackageId());
    return (focused ?? shown[0])?.key;
  });

  constructor() {
    afterRenderEffect(() => {
      this.rows();
      this.updateRange();
    });
    const update = () => this.updateRange();
    const events = ['scroll', 'resize'] as const;
    for (const event of events) window.addEventListener(event, update, { capture: true, passive: true });
    inject(DestroyRef).onDestroy(() => {
      for (const event of events) window.removeEventListener(event, update, { capture: true });
    });
  }

  showPackage(id: string, moveFocus: boolean): void {
    afterNextRender(() => {
      const index = this.rows().findIndex((row) => row.package?.id === id);
      if (index >= 0) this.showRow(index, moveFocus);
    }, { injector: this.injector });
  }

  protected activate(row: PackageTreeRow): void {
    this.focusedKey.set(row.key);
    if (row.package) this.openPackage.emit(row.package.id);
    else this.toggleRow.emit(row);
  }

  protected toggle(event: Event, row: PackageTreeRow): void {
    event.stopPropagation();
    this.focusedKey.set(row.key);
    this.toggleRow.emit(row);
  }

  protected handleKey(event: KeyboardEvent, row: PackageTreeRow): void {
    const rows = this.rows();
    const index = rows.findIndex(({ key }) => key === row.key);
    const parentIndex = () => rows.indexOf(rows.slice(0, index).filter(({ depth }) => depth < row.depth).pop()!);
    switch (event.key) {
      case 'ArrowDown':
        return this.moveTo(event, index + 1);
      case 'ArrowUp':
        return this.moveTo(event, index - 1);
      case 'Home':
        return this.moveTo(event, 0);
      case 'End':
        return this.moveTo(event, rows.length - 1);
      case 'ArrowRight':
        return row.childCount && !row.isOpen ? this.toggleByKey(event, row) : this.moveTo(event, row.isOpen ? index + 1 : index);
      case 'ArrowLeft':
        return row.isOpen ? this.toggleByKey(event, row) : this.moveTo(event, parentIndex());
      case 'Enter':
      case ' ':
        event.preventDefault();
        return this.activate(row);
    }
  }

  private toggleByKey(event: Event, row: PackageTreeRow): void {
    event.preventDefault();
    this.toggleRow.emit(row);
  }

  private moveTo(event: Event, index: number): void {
    event.preventDefault();
    if (this.rows()[index]) this.showRow(index, true);
  }

  protected showRow(index: number, moveFocus: boolean): void {
    if (index >= this.visibleRowCount()) {
      if (!moveFocus) return;
      this.showAllRows.set(true);
      afterNextRender(() => this.showRow(index, moveFocus), { injector: this.injector });
      return;
    }
    const { key } = this.rows()[index];
    const rowHeight = this.rowHeight();
    const host = this.element.nativeElement;
    const area = host.getBoundingClientRect();
    const scrollsItself = host.scrollHeight > host.clientHeight;
    const top = this.tree().nativeElement.getBoundingClientRect().top + index * rowHeight;
    const [visibleTop, visibleBottom] = scrollsItself ? [area.top, area.bottom] : [0, window.innerHeight];
    const distance = top < visibleTop ? top - visibleTop : Math.max(0, top + rowHeight - visibleBottom);
    if (distance && scrollsItself) host.scrollBy({ top: distance });
    else if (distance && moveFocus) window.scrollBy({ top: distance });
    this.updateRange();
    this.focusedKey.set(key);
    if (moveFocus) {
      afterNextRender(() => [...host.querySelectorAll<HTMLElement>('[role=treeitem]')].find(({ dataset }) => dataset['key'] === key)?.focus(), { injector: this.injector });
    }
  }

  private updateRange(): void {
    const area = this.element.nativeElement.getBoundingClientRect();
    const top = Math.max(area.top, 0);
    const bottom = Math.max(top, Math.min(area.bottom, window.innerHeight));
    const start = this.tree().nativeElement.getBoundingClientRect().top;
    const rowHeight = getRowHeight();
    this.rowHeight.set(rowHeight);
    const next = getVisibleRowRange(top - start, bottom - start, this.visibleRowCount(), rowHeight);
    this.range.update((range) => (range.start === next.start && range.end === next.end ? range : next));
  }
}
