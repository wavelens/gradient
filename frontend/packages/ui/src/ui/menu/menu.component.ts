/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import {
  ConnectedPosition,
  FlexibleConnectedPositionStrategy,
  FlexibleConnectedPositionStrategyOrigin,
  Overlay,
  OverlayRef,
} from '@angular/cdk/overlay';
import { TemplatePortal } from '@angular/cdk/portal';
import { disposeAnimated } from '../overlay/overlay-animation';
import { shiftPaneForScrollbarGutter } from '../overlay/overlay-scrollbar-gutter';
import {
  Component,
  OnDestroy,
  TemplateRef,
  ViewContainerRef,
  Injector,
  afterNextRender,
  inject,
  input,
  signal,
  viewChild,
  ChangeDetectionStrategy
} from '@angular/core';
import { NgTemplateOutlet } from '@angular/common';
import { RouterLink } from '@angular/router';
import { TooltipDirective } from '../tooltip/tooltip.directive';
import { MenuItem } from '../types';

const menuEdgeMargin = 16;

const DROPDOWN_POSITIONS: ConnectedPosition[] = [
  { originX: 'end', originY: 'bottom', overlayX: 'end', overlayY: 'top', offsetY: 4 },
  { originX: 'end', originY: 'top', overlayX: 'end', overlayY: 'bottom', offsetY: -4 },
  { originX: 'start', originY: 'bottom', overlayX: 'start', overlayY: 'top', offsetY: 4 },
  { originX: 'start', originY: 'top', overlayX: 'start', overlayY: 'bottom', offsetY: -4 },
];

const LEFT_EDGE_POSITIONS = DROPDOWN_POSITIONS.filter(({ overlayX }) => overlayX === 'start');

// A point origin collapses every corner onto the cursor, so the four entries
// only differ in which way the panel unfolds when it would leave the viewport.
const CONTEXT_POSITIONS: ConnectedPosition[] = [
  { originX: 'start', originY: 'bottom', overlayX: 'start', overlayY: 'top' },
  { originX: 'end', originY: 'bottom', overlayX: 'end', overlayY: 'top' },
  { originX: 'start', originY: 'top', overlayX: 'start', overlayY: 'bottom' },
  { originX: 'end', originY: 'top', overlayX: 'end', overlayY: 'bottom' },
];

let disabledReasonMenuSeq = 0;

@Component({
  selector: 'gr-menu',
  standalone: true,
  imports: [RouterLink, NgTemplateOutlet, TooltipDirective],
  template: `
    <ng-template #panel>
      <ul class="gr-menu" role="menu">
        @for (item of model(); track $index) {
          @if (item.separator) {
            <li class="gr-menu__separator" role="separator"></li>
          } @else if (item.submenuItems) {
            @let expanded = expandedTopLevelItemIndex() === $index;
            <li role="none">
              <button
                type="button"
                role="menuitem"
                class="gr-menu__item"
                aria-haspopup="menu"
                [attr.aria-expanded]="expanded"
                (click)="toggleSubmenuOfMenuItem($index)"
              >
                @if (item.icon) {
                  <span class="material-symbols-outlined gr-menu__icon" aria-hidden="true">{{ item.icon }}</span>
                }
                <span>{{ item.label }}</span>
                <span class="material-symbols-outlined gr-menu__icon gr-menu__chevron" aria-hidden="true">{{ expanded ? 'expand_less' : 'expand_more' }}</span>
              </button>
              @if (expanded) {
                <ul class="gr-menu__submenu" role="menu" [attr.aria-label]="item.label">
                  @for (child of item.submenuItems; track $index) {
                    <ng-container *ngTemplateOutlet="entry; context: { $implicit: child, reasonId: disabledReasonId + '-submenu-' + $index }" />
                  }
                </ul>
              }
            </li>
          } @else {
            <ng-container *ngTemplateOutlet="entry; context: { $implicit: item, reasonId: disabledReasonId + '-' + $index }" />
          }
        }
      </ul>
    </ng-template>

    <ng-template #entry let-item let-reasonId="reasonId">
      <li role="none">
        @if (item.routerLink && !item.disabled && !item.disabledReason) {
          <a
            role="menuitem"
            class="gr-menu__item"
            [class.gr-menu__item--danger]="item.danger"
            [routerLink]="item.routerLink"
            [queryParams]="item.queryParams ?? null"
            (click)="run(item)"
            (auxclick)="hide()"
          >
            @if (item.icon) {
              <span class="material-symbols-outlined gr-menu__icon" aria-hidden="true">{{ item.icon }}</span>
            }
            <span>{{ item.label }}</span>
          </a>
        } @else {
          <button
            type="button"
            role="menuitem"
            class="gr-menu__item"
            [class.gr-menu__item--danger]="item.danger"
            [disabled]="item.disabled"
            [grTooltip]="item.disabledReason ?? ''"
            tooltipPosition="left"
            [attr.aria-disabled]="item.disabledReason ? 'true' : null"
            [attr.aria-describedby]="item.disabledReason ? reasonId : null"
            (click)="run(item)"
          >
            @if (item.icon) {
              <span class="material-symbols-outlined gr-menu__icon" aria-hidden="true">{{ item.icon }}</span>
            }
            <span>{{ item.label }}</span>
          </button>
          @if (item.disabledReason) {
            <span class="sr-only" [id]="reasonId">{{ item.disabledReason }}</span>
          }
        }
      </li>
    </ng-template>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './menu.component.scss',
})
export class MenuComponent implements OnDestroy {
  model = input<readonly MenuItem[]>([]);

  protected disabledReasonId = `gr-menu-disabled-reason-${disabledReasonMenuSeq++}`;
  private panel = viewChild.required<TemplateRef<unknown>>('panel');
  private overlay = inject(Overlay);
  private vcr = inject(ViewContainerRef);
  private injector = inject(Injector);
  private ref?: OverlayRef;
  private returnFocus?: HTMLElement;
  private eventThatClosedMenu?: Event;
  private readonly openState = signal(false);
  protected readonly expandedTopLevelItemIndex = signal<number | null>(null);
  readonly isOpen = this.openState.asReadonly();

  ngOnDestroy(): void {
    this.ref?.dispose();
  }

  toggle(event: Event): void {
    if (event === this.eventThatClosedMenu) {
      this.eventThatClosedMenu = undefined;
      return;
    }
    if (this.ref?.hasAttached()) return this.hide();
    this.show((event.currentTarget ?? event.target) as HTMLElement);
  }

  show(origin: HTMLElement): void {
    const strategy = this.attach(origin, DROPDOWN_POSITIONS);
    const leftEdge = origin.getBoundingClientRect().right - this.ref!.overlayElement.offsetWidth;
    if (leftEdge < menuEdgeMargin) strategy.withPositions(LEFT_EDGE_POSITIONS);
  }

  /** Opens the menu at the cursor, replacing the browser's own context menu. */
  openAt(event: MouseEvent): void {
    event.preventDefault();
    // The Menu key raises `contextmenu` without pointer coordinates; anchor to
    // the element it fired on so keyboard users get the panel on their row.
    const keyboard = event.clientX === 0 && event.clientY === 0;
    const origin = keyboard
      ? ((event.currentTarget ?? event.target) as HTMLElement)
      : { x: event.clientX, y: event.clientY };
    this.attach(origin, CONTEXT_POSITIONS);
  }

  private attach(
    origin: FlexibleConnectedPositionStrategyOrigin,
    positions: ConnectedPosition[],
  ): FlexibleConnectedPositionStrategy {
    this.hide();
    this.expandedTopLevelItemIndex.set(null);
    this.returnFocus = origin instanceof HTMLElement ? origin : undefined;
    const positionStrategy = this.overlay
      .position()
      .flexibleConnectedTo(origin)
      .withFlexibleDimensions(false)
      .withViewportMargin(menuEdgeMargin)
      .withPositions(positions);
    this.ref = this.overlay.create({
      panelClass: 'gr-menu-panel',
      scrollStrategy: this.overlay.scrollStrategies.reposition(),
      positionStrategy,
    });
    this.ref.outsidePointerEvents().subscribe((event) => {
      if (event.type === 'auxclick' && event.button === 2) return;
      const insideOpener = this.returnFocus?.contains(event.target as Node);
      this.eventThatClosedMenu = insideOpener ? event : undefined;
      this.hide();
    });
    this.ref.keydownEvents().subscribe((e) => this.onKeydown(e));
    this.ref.attach(new TemplatePortal(this.panel(), this.vcr));
    shiftPaneForScrollbarGutter(this.ref);
    this.openState.set(true);
    const panel = this.ref.overlayElement;
    afterNextRender(() => this.items(panel)[0]?.focus(), { injector: this.injector });
    return positionStrategy;
  }

  hide(): void {
    const ref = this.ref;
    this.ref = undefined;
    this.openState.set(false);
    disposeAnimated(ref);
  }

  private close(): void {
    const target = this.returnFocus;
    this.hide();
    target?.focus();
  }

  private items(panel: HTMLElement): HTMLElement[] {
    return Array.from(
      panel.querySelectorAll<HTMLElement>('[role="menuitem"]:not([disabled])'),
    );
  }

  private onKeydown(event: KeyboardEvent): void {
    if (event.key === 'Escape' || event.key === 'Tab') {
      if (event.key === 'Escape') event.preventDefault();
      return this.close();
    }
    if (!this.ref) return;
    const items = this.items(this.ref.overlayElement);
    const current = items.indexOf(document.activeElement as HTMLElement);
    const next: Record<string, number> = {
      ArrowDown: (current + 1) % items.length,
      ArrowUp: current <= 0 ? items.length - 1 : current - 1,
      Home: 0,
      End: items.length - 1,
    };
    if (!(event.key in next) || !items.length) return;
    event.preventDefault();
    items[next[event.key]].focus();
  }

  protected toggleSubmenuOfMenuItem(index: number): void {
    this.expandedTopLevelItemIndex.update((expanded) => (expanded === index ? null : index));
  }

  protected run(item: MenuItem): void {
    if (item.disabledReason) return;
    this.close();
    item.command?.();
  }
}
