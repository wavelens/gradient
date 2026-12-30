/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { NgTemplateOutlet } from '@angular/common';
import { ChangeDetectionStrategy, Component, ElementRef, Injector, TemplateRef, afterNextRender, computed, contentChild, inject, input, signal } from '@angular/core';
import { ButtonComponent } from '@gradient/ui/ui';

@Component({
  selector: 'app-list-with-show-all',
  imports: [ButtonComponent, NgTemplateOutlet],
  template: `
    <ul [attr.aria-label]="label()">
      @for (row of visibleRows(); track $index) {
        <li tabindex="-1"><ng-container [ngTemplateOutlet]="rowTemplate()" [ngTemplateOutletContext]="{ $implicit: row }" /></li>
      }
      @if (more() > 0 && isComplete()) {
        <li class="more">and {{ more() }} more</li>
      }
    </ul>
    @if (!isComplete()) {
      <button grButton class="gr-button-padding-outside" type="button" text size="small" icon="expand_more" [label]="showAllLabel()" [attr.aria-label]="showAllLabel() + ', ' + label()" (click)="showAllRowsAndFocusFirstNew()"></button>
    }
  `,
  styleUrl: './list-with-show-all.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class ListWithShowAll<Row> {
  private readonly host = inject<ElementRef<HTMLElement>>(ElementRef);
  private readonly injector = inject(Injector);

  readonly label = input.required<string>();
  readonly rows = input.required<readonly Row[]>();
  readonly shortRows = input.required<readonly Row[]>();
  readonly count = input.required<number>();
  readonly more = input(0);

  protected readonly rowTemplate = contentChild.required(TemplateRef);

  private readonly expanded = signal(false);
  private readonly firstIncompleteRow = computed(() => {
    const short = this.shortRows();
    const index = this.rows().findIndex((row, position) => row !== short[position]);
    return index < 0 ? this.rows().length : index;
  });
  protected readonly isComplete = computed(() => this.expanded() || this.firstIncompleteRow() === this.rows().length);
  protected readonly visibleRows = computed(() => (this.isComplete() ? this.rows() : this.shortRows()));
  protected readonly showAllLabel = computed(() => (this.more() > 0 ? `Show ${this.count() - this.more()} of ${this.count()}` : `Show all ${this.count()}`));

  protected showAllRowsAndFocusFirstNew(): void {
    const firstNew = this.firstIncompleteRow();
    this.expanded.set(true);
    afterNextRender(() => this.host.nativeElement.querySelectorAll<HTMLElement>('li')[firstNew]?.focus(), { injector: this.injector });
  }
}
