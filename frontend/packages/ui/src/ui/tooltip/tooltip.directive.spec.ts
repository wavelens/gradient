/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { FlexibleConnectedPositionStrategy } from '@angular/cdk/overlay';
import { Component, signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { TooltipDirective } from './tooltip.directive';

@Component({
  standalone: true,
  imports: [TooltipDirective],
  template: `<button class="target" [grTooltip]="text()" tooltipPosition="bottom">Run</button>`,
})
class HostComponent {
  text = signal('Re-run this evaluation');
}

function render() {
  TestBed.configureTestingModule({ imports: [HostComponent] });
  const fixture = TestBed.createComponent(HostComponent);
  fixture.detectChanges();
  return { fixture, target: () => fixture.nativeElement.querySelector('.target') as HTMLElement };
}

@Component({
  standalone: true,
  imports: [TooltipDirective],
  template: `
    <button class="outside" grTooltip="Reason" tooltipPosition="right">Run</button>
    <ul class="gr-menu" id="menu"><li><ul class="gr-menu__submenu" id="submenu"><li><button class="in-submenu" grTooltip="Reason" tooltipPosition="right">Run</button></li></ul></li></ul>
  `,
})
class SidePositionsHostComponent {}

function triedPositions(selector: string) {
  const positions = vi.spyOn(FlexibleConnectedPositionStrategy.prototype, 'withPositions');
  onTestFinished(() => void vi.restoreAllMocks());
  const fixture = TestBed.createComponent(SidePositionsHostComponent);
  fixture.detectChanges();
  (fixture.nativeElement as HTMLElement).querySelector(selector)!.dispatchEvent(new MouseEvent('mouseenter'));
  return positions.mock.calls[0][0].map(({ originX, originY, offsetY }) => [originX, originY, offsetY]);
}

const tip = () => document.querySelector('.gr-tooltip');

describe('TooltipDirective', () => {
  it('shows the text on hover and hides it again on leave', () => {
    const { fixture, target } = render();
    expect(tip()).toBeNull();
    target().dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    expect(tip()!.textContent).toContain('Re-run this evaluation');
    target().dispatchEvent(new MouseEvent('mouseleave'));
    fixture.detectChanges();
    expect(tip()).toBeNull();
  });

  it('also opens on keyboard focus', () => {
    const { fixture, target } = render();
    target().dispatchEvent(new FocusEvent('focus'));
    fixture.detectChanges();
    expect(tip()).toBeTruthy();
  });

  it('stays away when there is no text', () => {
    const { fixture, target } = render();
    fixture.componentInstance.text.set('');
    fixture.detectChanges();
    target().dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    expect(tip()).toBeNull();
  });

  it('hides an open tooltip once its text turns empty and follows text changes', () => {
    const { fixture, target } = render();
    target().dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    fixture.componentInstance.text.set('Start is running');
    fixture.detectChanges();
    expect(tip()!.textContent).toContain('Start is running');
    fixture.componentInstance.text.set('');
    fixture.detectChanges();
    expect(tip()).toBeNull();
  });

  it('hides when the pointer moves off a disabled host that sends no mouseleave', () => {
    const { fixture, target } = render();
    target().dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    target().dispatchEvent(new PointerEvent('pointermove', { bubbles: true }));
    expect(tip()).toBeTruthy();
    document.body.dispatchEvent(new PointerEvent('pointermove', { bubbles: true }));
    expect(tip()).toBeNull();
  });

  it('does not stack overlays when hover fires twice', () => {
    const { fixture, target } = render();
    target().dispatchEvent(new MouseEvent('mouseenter'));
    target().dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    expect(document.querySelectorAll('.gr-tooltip')).toHaveLength(1);
  });

  it('is tried at the side first, then below and above its host', () => {
    expect(triedPositions('.outside')).toEqual([['end', 'center', undefined], ['start', 'center', undefined], ['center', 'bottom', 6], ['center', 'top', -6]]);
  });

  it('is never placed over an item of a menu, not even from a submenu', () => {
    const box = (top: number, bottom: number) => new DOMRect(0, top, 100, bottom - top);
    vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
      return this.id === 'menu' ? box(100, 400) : this.id === 'submenu' ? box(200, 300) : box(210, 240);
    });
    expect(triedPositions('.in-submenu').slice(2)).toEqual([['center', 'bottom', 166], ['center', 'top', -116]]);
  });

  it('is torn down with the host', () => {
    const { fixture, target } = render();
    target().dispatchEvent(new MouseEvent('mouseenter'));
    fixture.detectChanges();
    fixture.destroy();
    expect(tip()).toBeNull();
  });
});
