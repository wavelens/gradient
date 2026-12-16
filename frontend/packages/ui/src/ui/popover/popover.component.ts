/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ESCAPE } from '@angular/cdk/keycodes';
import { Overlay, OverlayRef } from '@angular/cdk/overlay';
import { TemplatePortal } from '@angular/cdk/portal';
import { disposeAnimated } from '../overlay/overlay-animation';
import {
  Component,
  Injector,
  OnDestroy,
  TemplateRef,
  ViewContainerRef,
  afterNextRender,
  booleanAttribute,
  input,
  inject,
  signal,
  viewChild,
  ChangeDetectionStrategy
} from '@angular/core';

/// Click-anchored overlay. Callers keep a template reference and call
/// `toggle($event)` from the element the panel should hang off.
@Component({
  selector: 'gr-popover',
  standalone: true,
  template: `
    <ng-template #panel>
      <div class="gr-popover" [class.gr-popover--wide]="wide()" role="dialog" tabindex="-1"
           [attr.aria-label]="ariaLabel() || null"><ng-content /></div>
    </ng-template>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './popover.component.scss',
})
export class PopoverComponent implements OnDestroy {
  wide = input(false, { transform: booleanAttribute });
  ariaLabel = input('');
  readonly open = signal(false);
  private panel = viewChild.required<TemplateRef<unknown>>('panel');
  private overlay = inject(Overlay);
  private vcr = inject(ViewContainerRef);
  private injector = inject(Injector);
  private ref?: OverlayRef;
  private origin?: HTMLElement;

  ngOnDestroy(): void {
    this.ref?.dispose();
  }

  toggle(event: Event): void {
    if (this.ref?.hasAttached()) return this.hide();
    this.show((event.currentTarget ?? event.target) as HTMLElement);
  }

  show(origin: HTMLElement): void {
    this.hide();
    this.ref = this.overlay.create({
      hasBackdrop: true,
      backdropClass: 'cdk-overlay-transparent-backdrop',
      panelClass: 'gr-popover-panel',
      scrollStrategy: this.overlay.scrollStrategies.reposition(),
      positionStrategy: this.overlay
        .position()
        .flexibleConnectedTo(origin)
        .withFlexibleDimensions(false)
        .withViewportMargin(16)
        .withPositions([
          { originX: 'start', originY: 'bottom', overlayX: 'start', overlayY: 'top', offsetY: 4 },
          { originX: 'start', originY: 'top', overlayX: 'start', overlayY: 'bottom', offsetY: -4 },
        ]),
    });
    this.origin = origin;
    this.ref.backdropClick().subscribe(() => this.hide());
    this.ref.keydownEvents().subscribe((e) => e.keyCode === ESCAPE && this.hide());
    this.ref.attach(new TemplatePortal(this.panel(), this.vcr));
    this.open.set(true);
    const pane = this.ref.overlayElement;
    afterNextRender(() => pane.querySelector<HTMLElement>('.gr-popover')?.focus(), { injector: this.injector });
  }

  hide(): void {
    const ref = this.ref;
    this.ref = undefined;
    this.open.set(false);
    if (ref?.overlayElement.contains(document.activeElement)) this.origin?.focus();
    disposeAnimated(ref);
  }
}
