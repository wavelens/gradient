/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, ElementRef, afterNextRender, booleanAttribute, inject, input } from '@angular/core';

@Component({
  selector: 'gr-list-detail-layout',
  template: `
    <div class="list"><ng-content select="[slot=list]" /></div>
    <div class="opened-entry"><ng-content /></div>
  `,
  styleUrl: './list-detail-layout.component.scss',
  changeDetection: ChangeDetectionStrategy.OnPush,
  host: { '[class.shows-opened-entry]': 'showOpenedEntry()' },
})
export class ListDetailLayoutComponent {
  private readonly element = inject<ElementRef<HTMLElement>>(ElementRef).nativeElement;

  readonly showOpenedEntry = input(false, { transform: booleanAttribute });

  constructor() {
    const update = () => this.updateListPanelMaxHeight();
    window.addEventListener('resize', update);
    const observer = window.ResizeObserver && new ResizeObserver(() => requestAnimationFrame(update));
    observer?.observe(document.body);
    afterNextRender(() => {
      observer?.observe(this.find('.opened-entry'));
      update();
    });
    inject(DestroyRef).onDestroy(() => {
      observer?.disconnect();
      window.removeEventListener('resize', update);
    });
  }

  private updateListPanelMaxHeight(): void {
    const stickyListEdgeGap = parseFloat(getComputedStyle(this.find('.list')).top);
    const topOnPage = this.element.getBoundingClientRect().top + window.scrollY;
    const maxHeight = Math.round(Math.max(
      window.innerHeight - topOnPage - stickyListEdgeGap,
      Math.min(window.innerHeight - 2 * stickyListEdgeGap, this.find('.opened-entry').offsetHeight),
    ));
    this.element.style.setProperty('--list-panel-max-height', `${maxHeight}px`);
  }

  private find(selector: string): HTMLElement {
    return this.element.querySelector<HTMLElement>(selector)!;
  }
}
