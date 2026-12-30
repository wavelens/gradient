/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { CdkTrapFocus, InteractivityChecker } from '@angular/cdk/a11y';
import { IconComponent } from '../icon/icon.component';
import { ButtonComponent } from '../button/button.component';
import { MessageBannerComponent } from '../message-banner/message-banner.component';
import { ESCAPE } from '@angular/cdk/keycodes';
import { Overlay, OverlayRef } from '@angular/cdk/overlay';
import { TemplatePortal } from '@angular/cdk/portal';
import { detachAnimated } from '../overlay/overlay-animation';
import { HtmlOverflowHiddenScrollStrategy } from '../overlay/scroll-strategy';
import { FormErrors } from '../form-field/form-errors';
import {
  Component,
  DestroyRef,
  Injector,
  OnDestroy,
  ViewContainerRef,
  afterNextRender,
  booleanAttribute,
  effect,
  inject,
  input,
  model,
  output,
  signal,
  viewChild,
  ChangeDetectionStrategy
} from '@angular/core';
import { TemplateRef } from '@angular/core';

let dialogSeq = 0;
const formFieldSelector = '.gr-dialog__content :is(input, select, textarea, [role=combobox])';

/// CDK modal overlay. Esc, backdrop, and close button close it. Three inputs drive close confirmation. Requests set `busy`. One-time secrets turn `closable` off. Unsaved edit forms turn `confirmDiscard` on. `readOnly` can turn all fields off and replace the footer with a single close button. `close(afterClose)` can run `afterClose` on dialog close and can discard it on continued editing. Ctrl+Enter does not resubmit while busy.
@Component({
  selector: 'gr-dialog',
  standalone: true,
  imports: [IconComponent, ButtonComponent, CdkTrapFocus, MessageBannerComponent],
  providers: [FormErrors],
  template: `
    <ng-template #panel>
      <div
        class="gr-dialog"
        role="dialog"
        aria-modal="true"
        [attr.aria-labelledby]="titleId"
        [attr.aria-busy]="busy() || null"
        [style.width]="width()"
        cdkTrapFocus
      >
        <div class="gr-dialog__header">
          <h2 class="gr-dialog__title" [id]="titleId">{{ header() }}</h2>
          @if (closable()) {
            <button type="button" class="gr-dialog__close" aria-label="Close" [disabled]="busy()" (click)="close()">
              <gr-icon name="close" />
            </button>
          }
        </div>
        <div class="gr-dialog__content">
          <fieldset class="gr-dialog__fields" [disabled]="readOnly()"><ng-content /></fieldset>
        </div>
        @if (error(); as message) {
          <div class="gr-dialog__error"><gr-message-banner type="error">{{ message }}</gr-message-banner></div>
        }
        @if (isDiscardChangesPromptVisible()) {
          <div class="gr-dialog__discard">
            <p class="gr-dialog__discard-question" role="alert">Discard changes?</p>
            <button grButton type="button" severity="secondary" label="Continue editing" (click)="hideDiscardPromptAndReturnToForm()"></button>
            <button grButton type="button" severity="danger" label="Discard" (click)="discardEditsAndClose()"></button>
          </div>
        }
        <div class="gr-dialog__footer" [hidden]="isDiscardChangesPromptVisible()">
          @if (readOnly()) {
            <button grButton type="button" label="Close" (click)="close()"></button>
          } @else {
            <ng-content select="[grDialogFooter]" />
          }
        </div>
      </div>
    </ng-template>
  `,
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './dialog.component.scss',
})
export class DialogComponent implements OnDestroy {
  visible = model(false);
  header = input('');
  width = input('420px');
  closable = input(true, { transform: booleanAttribute });
  error = input<string | null>(null);
  busy = input(false, { transform: booleanAttribute });
  confirmDiscard = input(false, { transform: booleanAttribute });
  readOnly = input(false, { transform: booleanAttribute });
  hide = output<void>();

  private panel = viewChild.required<TemplateRef<unknown>>('panel');
  protected titleId = `gr-dialog-title-${dialogSeq++}`;
  private overlay = inject(Overlay);
  private vcr = inject(ViewContainerRef);
  private injector = inject(Injector);
  private checker = inject(InteractivityChecker);
  private destroyRef = inject(DestroyRef);
  private ref?: OverlayRef;
  private leaving = false;
  private elementFocusedBeforeDialogOpened: HTMLElement | null = null;
  readonly isDiscardChangesPromptVisible = signal(false);
  private runAfterClose: (() => void) | null = null;
  private contentObserver?: MutationObserver;

  constructor() {
    effect(() => (this.visible() ? this.open() : this.detach()));
  }

  ngOnDestroy(): void {
    this.contentObserver?.disconnect();
    this.ref?.dispose();
  }

  close(afterClose?: () => void): void {
    if (!this.closable() || this.busy()) return;
    this.runAfterClose = afterClose ?? null;
    if (!this.confirmDiscard() || this.readOnly()) {
      this.hideAndRunAfterClose();
      return;
    }
    this.isDiscardChangesPromptVisible.set(true);
    afterNextRender(() => this.ref?.overlayElement.querySelector<HTMLElement>('.gr-dialog__discard button')?.focus(), {
      injector: this.injector,
    });
  }

  protected hideDiscardPromptAndReturnToForm(): void {
    this.runAfterClose = null;
    this.isDiscardChangesPromptVisible.set(false);
    afterNextRender(() => this.focusInitialElementThenFirstFormFieldThenFooterButton(), { injector: this.injector });
  }

  protected discardEditsAndClose(): void {
    this.isDiscardChangesPromptVisible.set(false);
    this.hideAndRunAfterClose();
  }

  private hideAndRunAfterClose(): void {
    const afterClose = this.runAfterClose;
    this.runAfterClose = null;
    this.visible.set(false);
    afterClose?.();
  }

  private open(): void {
    if (this.ref?.hasAttached()) return;
    this.isDiscardChangesPromptVisible.set(false);
    this.runAfterClose = null;
    this.elementFocusedBeforeDialogOpened = document.activeElement as HTMLElement | null;
    this.ref ??= this.createOverlay();
    this.ref.attach(new TemplatePortal(this.panel(), this.vcr));
    afterNextRender(() => {
      this.focusInitialElementThenFirstFormFieldThenFooterButton();
      this.focusFirstFormFieldOncePresentUnlessFocusMoved();
    }, { injector: this.injector });
  }

  private focusInitialElementThenFirstFormFieldThenFooterButton(): void {
    const target =
      this.ref?.overlayElement.querySelector<HTMLElement>('[cdkFocusInitial]') ??
      this.firstTabbable(formFieldSelector) ??
      this.firstTabbable('.gr-dialog__footer :is(button, a[href])') ??
      this.firstTabbable('button, a[href], input, select, textarea, [tabindex]');
    target?.focus();
  }

  private focusFirstFormFieldOncePresentUnlessFocusMoved(): void {
    const panel = this.ref?.overlayElement;
    if (!panel?.querySelector('.gr-dialog__content [aria-busy="true"]') || this.firstTabbable(formFieldSelector)) return;
    const focused = document.activeElement;
    this.contentObserver = new MutationObserver(() => {
      const moved = document.activeElement !== focused;
      const field = this.firstTabbable(formFieldSelector);
      if (!moved && !field) return;
      this.contentObserver?.disconnect();
      if (!moved) field?.focus();
    });
    this.contentObserver.observe(panel, { childList: true, subtree: true });
  }

  private firstTabbable(selector: string): HTMLElement | undefined {
    return Array.from(this.ref?.overlayElement.querySelectorAll<HTMLElement>(selector) ?? [])
      .find((el) => this.checker.isFocusable(el) && this.checker.isTabbable(el));
  }

  private createOverlay(): OverlayRef {
    const ref = this.overlay.create({
      hasBackdrop: true,
      backdropClass: 'gr-dialog-backdrop',
      panelClass: 'gr-dialog-panel',
      scrollStrategy: new HtmlOverflowHiddenScrollStrategy(),
      positionStrategy: this.overlay.position().global().centerHorizontally().centerVertically(),
    });
    ref.keydownEvents().subscribe((e) => {
      if (e.keyCode === ESCAPE) {
        if (this.isDiscardChangesPromptVisible()) this.hideDiscardPromptAndReturnToForm();
        else this.close();
      }
      if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) this.submit(ref, e);
    });
    ref.backdropClick().subscribe(() => this.close());
    return ref;
  }

  private restoreFocusToOpenerOrMainContent(): void {
    const opener = this.elementFocusedBeforeDialogOpened;
    this.elementFocusedBeforeDialogOpened = null;
    const target = opener?.isConnected ? opener : document.getElementById('main-content');
    target?.focus({ preventScroll: true });
  }

  private submit(ref: OverlayRef, event: KeyboardEvent): void {
    if (this.busy() || this.readOnly() || this.isDiscardChangesPromptVisible()) {
      event.preventDefault();
      return;
    }
    const actions = ref.overlayElement.querySelectorAll<HTMLButtonElement>(
      '.gr-dialog__footer button:not(.gr-button--secondary):not(.gr-button--loading):not(:disabled)',
    );
    const primary = actions[actions.length - 1];
    if (!primary) return;
    event.preventDefault();
    primary.click();
  }

  private detach(): void {
    if (this.leaving || !this.ref?.hasAttached()) return;
    this.contentObserver?.disconnect();
    this.leaving = true;
    detachAnimated(this.ref, () => {
      this.leaving = false;
      if (this.destroyRef.destroyed) return;
      this.restoreFocusToOpenerOrMainContent();
      this.hide.emit();
    });
  }
}
