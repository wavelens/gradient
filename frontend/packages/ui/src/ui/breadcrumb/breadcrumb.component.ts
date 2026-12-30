/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DestroyRef, ElementRef, afterNextRender, afterRenderEffect, inject, input } from '@angular/core';
import { RouterLink, type UrlTree } from '@angular/router';
import { SkeletonComponent } from '../skeleton/skeleton.component';

// A `null` label is a name still loading; it shows as a placeholder.
export interface Crumb {
  label: string | null;
  link?: unknown[] | UrlTree;
}

const longestBreadcrumbLabel = 8;

@Component({
  selector: 'gr-breadcrumb',
  standalone: true,
  imports: [RouterLink, SkeletonComponent],
  template: `
    <nav class="breadcrumb" aria-label="Breadcrumb">
      @for (crumb of trail(); track $index; let last = $last) {
        @if (last || !crumb.link) {
          <span class="breadcrumb-current" [class.breadcrumb-name]="isNameLong(crumb.label)" [attr.aria-current]="last ? 'page' : null" [attr.title]="crumb.label">
            @if (crumb.label === null) { <gr-skeleton width="8ch" /> } @else { {{ crumb.label }} }
          </span>
        } @else {
          <a class="breadcrumb-link" [class.breadcrumb-name]="isNameLong(crumb.label)" [routerLink]="crumb.link" [attr.title]="crumb.label">
            @if (crumb.label === null) { <gr-skeleton width="8ch" /> } @else { {{ crumb.label }} }
          </a>
        }
        @if (!last) { <span class="breadcrumb-separator" aria-hidden="true">/</span> }
      }
    </nav>
  `,
  styles: `
    .breadcrumb > * { flex: none; }
    .breadcrumb > .breadcrumb-name { flex: 0 1 auto; }
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class BreadcrumbComponent {
  trail = input.required<Crumb[]>();
  private host = inject<ElementRef<HTMLElement>>(ElementRef).nativeElement;

  constructor() {
    afterRenderEffect(() => {
      this.trail();
      this.fitShortenedNamesToEllipsis();
    });
    const destroyRef = inject(DestroyRef);
    afterNextRender(() => {
      if (typeof ResizeObserver === 'undefined') return;
      const resize = new ResizeObserver(() => this.fitShortenedNamesToEllipsis());
      for (const element of [this.host, this.host.parentElement!]) resize.observe(element);
      void document.fonts.ready.then(() => this.fitShortenedNamesToEllipsis());
      destroyRef.onDestroy(() => resize.disconnect());
    });
  }

  protected isNameLong(label: string | null): boolean {
    return !!label && label.length > longestBreadcrumbLabel;
  }

  private fitShortenedNamesToEllipsis(): void {
    const names = [...this.host.querySelectorAll<HTMLElement>('.breadcrumb-name')];
    for (const name of names) name.style.width = '';
    const shortened = names.filter((name) => name.scrollWidth > name.clientWidth);
    const context = shortened.length ? document.createElement('canvas').getContext('2d') : null;
    if (!context) return;
    const { fontStyle, fontWeight, fontSize, fontFamily } = getComputedStyle(shortened[0]);
    context.font = `${fontStyle} ${fontWeight} ${fontSize} ${fontFamily}`;
    const widths = shortened.map((name) => {
      const available = name.getBoundingClientRect().width;
      const label = name.textContent!.trim();
      const cuts = Array.from(label, (_, end) => Math.ceil(context.measureText(`${label.slice(0, end).trimEnd()}…`).width) + 1);
      return Math.max(...cuts.filter((width) => width <= available));
    });
    shortened.forEach((name, index) => (name.style.width = `${widths[index]}px`));
  }
}
