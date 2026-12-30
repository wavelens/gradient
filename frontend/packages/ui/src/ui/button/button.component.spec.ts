/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { ButtonComponent, ButtonSeverity } from './button.component';
import { TooltipDirective } from '../tooltip/tooltip.directive';

@Component({
  standalone: true,
  imports: [ButtonComponent],
  template: `
    <button
      grButton
      [label]="label()"
      [icon]="icon()"
      [iconPos]="iconPos()"
      [severity]="severity()"
      [loading]="loading()"
      [disabled]="disabled()"
      [size]="size()"
      (click)="clicks = clicks + 1"
    >{{ projected() }}</button>
  `,
})
class HostComponent {
  label = signal('Save');
  icon = signal('');
  iconPos = signal<'left' | 'right'>('left');
  severity = signal<ButtonSeverity>('primary');
  loading = signal(false);
  disabled = signal(false);
  size = signal<'small' | 'normal'>('normal');
  projected = signal('');
  clicks = 0;
}

@Component({
  standalone: true,
  imports: [ButtonComponent, TooltipDirective],
  template: `
    <button grButton label="Delete" [disabledReason]="reason()" (click)="clicks = clicks + 1"></button>
    <button grButton icon="delete" grTooltip="Delete" [disabledReason]="reason()"></button>
  `,
})
class ReasonHostComponent {
  reason = signal<string | null>('Only admins can delete roles');
  clicks = 0;
}

@Component({
  standalone: true,
  imports: [ButtonComponent],
  template: `<a grButton label="Releases" icon="new_releases" [badge]="badge()" badgeLabel="open questions" [badgeWarning]="warning()"></a>`,
})
class BadgeHostComponent {
  badge = signal(3);
  warning = signal<string | null>(null);
}

function render() {
  TestBed.configureTestingModule({ imports: [HostComponent] });
  const fixture = TestBed.createComponent(HostComponent);
  fixture.detectChanges();
  return { fixture, btn: () => fixture.nativeElement.querySelector('button') as HTMLButtonElement };
}

describe('ButtonComponent', () => {
  it('renders the label', () => {
    const { btn } = render();
    expect(btn().textContent).toContain('Save');
  });

  it('carries the severity class and defaults to primary', () => {
    const { fixture, btn } = render();
    expect(btn().classList).toContain('gr-button--primary');
    fixture.componentInstance.severity.set('danger');
    fixture.detectChanges();
    expect(btn().classList).toContain('gr-button--danger');
    expect(btn().classList).not.toContain('gr-button--primary');
  });

  it('leaves the native disabled property to the caller', () => {
    const { fixture, btn } = render();
    expect(btn().disabled).toBe(false);
    fixture.componentInstance.disabled.set(true);
    fixture.detectChanges();
    expect(btn().disabled).toBe(true);
  });

  it('renders an icon as a material symbol before the label', () => {
    const { fixture, btn } = render();
    fixture.componentInstance.icon.set('add');
    fixture.detectChanges();
    const icon = btn().querySelector('.gr-button__icon')!;
    expect(icon.textContent).toBe('add');
    expect(icon.classList).toContain('material-symbols-outlined');
    expect(icon.compareDocumentPosition(btn().querySelector('.gr-button__label')!))
      .toBe(Node.DOCUMENT_POSITION_FOLLOWING);
  });

  it('puts the icon after the label when iconPos is right', () => {
    const { fixture, btn } = render();
    fixture.componentInstance.icon.set('arrow_forward');
    fixture.componentInstance.iconPos.set('right');
    fixture.detectChanges();
    expect(btn().querySelector('.gr-button__icon')!.compareDocumentPosition(btn().querySelector('.gr-button__label')!))
      .toBe(Node.DOCUMENT_POSITION_PRECEDING);
  });

  it('swaps the icon for a spinner and marks itself busy while loading', () => {
    const { fixture, btn } = render();
    fixture.componentInstance.icon.set('add');
    fixture.componentInstance.loading.set(true);
    fixture.detectChanges();
    expect(btn().querySelector('.gr-button__spinner')).toBeTruthy();
    expect(btn().querySelector('.gr-button__icon')).toBeNull();
    expect(btn().getAttribute('aria-busy')).toBe('true');
  });

  it('ignores a second click while its request is still running', () => {
    const { fixture, btn } = render();
    btn().click();
    fixture.componentInstance.loading.set(true);
    fixture.detectChanges();
    btn().click();
    btn().dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' }));
    btn().click();
    expect(fixture.componentInstance.clicks).toBe(1);
    fixture.componentInstance.loading.set(false);
    fixture.detectChanges();
    btn().click();
    expect(fixture.componentInstance.clicks).toBe(2);
  });

  it('marks itself icon-only when there is an icon but no label', () => {
    const { fixture, btn } = render();
    fixture.componentInstance.icon.set('delete');
    fixture.componentInstance.label.set('');
    fixture.detectChanges();
    expect(btn().classList).toContain('gr-button--icon-only');
  });

  it('projects content for callers that do not use label', () => {
    const { fixture, btn } = render();
    fixture.componentInstance.label.set('');
    fixture.componentInstance.projected.set('Projected');
    fixture.detectChanges();
    expect(btn().textContent).toContain('Projected');
  });

  it('explains a disabled action to keyboard, screen reader and mouse users and blocks its click', () => {
    TestBed.configureTestingModule({ imports: [ReasonHostComponent] });
    const fixture = TestBed.createComponent(ReasonHostComponent);
    fixture.detectChanges();
    const [plain, withTooltip] = Array.from(fixture.nativeElement.querySelectorAll('button')) as HTMLButtonElement[];
    const tip = () => document.querySelector('.gr-tooltip');

    expect(plain.disabled).toBe(false);
    expect(plain.getAttribute('aria-disabled')).toBe('true');
    expect(plain.hasAttribute('tabindex')).toBe(false);
    const description = document.getElementById(plain.getAttribute('aria-describedby')!)!;
    expect(description.textContent).toBe('Only admins can delete roles');
    expect(description.hidden).toBe(true);
    plain.click();
    expect(fixture.componentInstance.clicks).toBe(0);

    plain.dispatchEvent(new FocusEvent('focus'));
    expect(tip()!.textContent).toContain('Only admins can delete roles');
    plain.dispatchEvent(new FocusEvent('blur'));
    expect(tip()).toBeNull();

    withTooltip.dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    expect(Array.from(document.querySelectorAll('.gr-tooltip')).map((t) => t.textContent)).toEqual(['Only admins can delete roles']);
    withTooltip.dispatchEvent(new MouseEvent('mouseleave'));

    fixture.componentInstance.reason.set(null);
    fixture.detectChanges();
    expect(plain.hasAttribute('aria-disabled')).toBe(false);
    expect(plain.hasAttribute('aria-describedby')).toBe(false);
    plain.click();
    expect(fixture.componentInstance.clicks).toBe(1);
    withTooltip.dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    expect(tip()!.textContent).toContain('Delete');
  });

  it('applies the small size class only when asked', () => {
    const { fixture, btn } = render();
    expect(btn().classList).not.toContain('gr-button--small');
    fixture.componentInstance.size.set('small');
    fixture.detectChanges();
    expect(btn().classList).toContain('gr-button--small');
  });
});

describe('ButtonComponent badge', () => {
  function link(badge: number, warning: string | null = null): HTMLElement {
    const fixture = TestBed.createComponent(BadgeHostComponent);
    fixture.componentInstance.badge.set(badge);
    fixture.componentInstance.warning.set(warning);
    fixture.detectChanges();
    return fixture.nativeElement.querySelector('a');
  }

  it('shows the badge, also on phones where the label is hidden and reads it to screen readers', () => {
    const button = link(3);
    const badge = button.querySelector('.gr-button__badge')!;
    expect(badge.closest('.gr-button__label')).toBeNull();
    expect(button.querySelector('.gr-button__label')?.textContent).toBe('Releases');
    expect(badge.querySelector('gr-badge')?.textContent?.trim()).toBe('3');
    expect(badge.querySelector('.gr-button__badge-label')?.textContent?.trim()).toBe('open questions');
  });

  it('no badge for 0', () => {
    expect(link(0).querySelector('.gr-button__badge')).toBeNull();
  });

  it('a warning sign next to the number for a failed release', () => {
    const button = link(3, 'Reading failed');
    expect(button.querySelector('.gr-button__badge gr-icon')).not.toBeNull();
    expect(button.textContent).toContain('Reading failed');
    expect(link(0, 'Reading failed').querySelector('.gr-button__badge gr-icon')).not.toBeNull();
  });
});
