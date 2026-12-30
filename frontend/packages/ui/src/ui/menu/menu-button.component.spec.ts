/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { MenuItem } from '../types';
import { MenuButtonComponent } from './menu-button.component';

function render(items: MenuItem[]) {
  TestBed.configureTestingModule({ imports: [MenuButtonComponent], providers: [provideRouter([])] });
  const fixture = TestBed.createComponent(MenuButtonComponent);
  fixture.componentRef.setInput('items', items);
  fixture.componentRef.setInput('label', 'Actions for CI key');
  fixture.detectChanges();
  return fixture;
}

describe('MenuButtonComponent', () => {
  afterEach(() => document.querySelectorAll('.cdk-overlay-container').forEach((el) => (el.innerHTML = '')));

  it('opens the menu from a labelled icon button', () => {
    const fixture = render([{ label: 'Regenerate', icon: 'refresh' }]);
    const button = (fixture.nativeElement as HTMLElement).querySelector('button')!;
    expect(button.getAttribute('aria-label')).toBe('Actions for CI key');
    expect(button.getAttribute('aria-expanded')).toBe('false');
    button.click();
    fixture.detectChanges();
    expect(button.getAttribute('aria-expanded')).toBe('true');
    expect(document.querySelector('[role=menu]')?.textContent).toContain('Regenerate');
  });

  it('can leave out the background of the button', () => {
    const fixture = render([{ label: 'Regenerate' }]);
    const button = (fixture.nativeElement as HTMLElement).querySelector('button')!;
    expect(button.classList).not.toContain('gr-button--text');
    fixture.componentRef.setInput('text', true);
    fixture.detectChanges();
    expect(button.classList).toContain('gr-button--text');
  });

  it('renders nothing without items', () => {
    expect((render([]).nativeElement as HTMLElement).querySelector('button')).toBeNull();
  });
});
