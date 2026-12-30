/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { BorderedRowListComponent } from './bordered-row-list.component';

@Component({
  standalone: true,
  imports: [BorderedRowListComponent],
  template: `
    <gr-bordered-row-list title="gateway">
      <button slot="footer">Show older</button>
      <button slot="actions">Settings</button>
      <span slot="after-title">4 releases to fix</span>
      <p role="listitem">1.0.0</p>
    </gr-bordered-row-list>
  `,
})
class HostComponent {}

@Component({
  standalone: true,
  imports: [BorderedRowListComponent],
  template: `
    <gr-bordered-row-list title="Own licenses" emptyText="Licenses of suppliers.">
      @for (license of licenses(); track license) {
        <p role="listitem">{{ license }}</p>
      }
    </gr-bordered-row-list>
  `,
})
class LicensesComponent {
  readonly licenses = signal<string[]>([]);
}

const text = (element: Element | null) => element?.textContent?.trim();

describe('gr-bordered-row-list', () => {
  function render(): HTMLElement {
    const fixture = TestBed.createComponent(HostComponent);
    fixture.detectChanges();
    return (fixture.nativeElement as HTMLElement).querySelector<HTMLElement>('gr-bordered-row-list')!;
  }

  it('has its rows as direct children of the list, because the rows use its columns', () => {
    expect([...render().querySelector('[role=list]')!.children].map(text)).toEqual(['1.0.0']);
  });

  it('names the list after its title and keeps the header and the footer outside of the list', () => {
    const list = render();
    expect(list.querySelector('[role=list]')!.getAttribute('aria-label')).toBe('gateway');
    expect(text(list.querySelector('header h2'))).toBe('gateway');
    expect([...list.querySelectorAll('header span, header button')].map(text)).toEqual(['4 releases to fix', 'Settings']);
    expect(text(list.querySelector('.bordered-row-list__footer'))).toBe('Show older');
  });

  it('takes the shared columns and the description of the headings that it names', () => {
    const fixture = TestBed.createComponent(BorderedRowListComponent);
    const host = fixture.nativeElement as HTMLElement;
    fixture.componentRef.setInput('title', 'gateway');
    fixture.detectChanges();
    expect(host.classList).not.toContain('has-shared-columns');
    expect(host.querySelector('[role=list]')!.hasAttribute('aria-describedby')).toBe(false);

    fixture.componentRef.setInput('columnHeadingsId', 'release-columns');
    fixture.detectChanges();
    expect(host.classList).toContain('has-shared-columns');
    expect(host.querySelector('[role=list]')!.getAttribute('aria-describedby')).toBe('release-columns');
  });

  it('says what belongs into an empty list, outside of the list', () => {
    const fixture = TestBed.createComponent(BorderedRowListComponent);
    fixture.componentRef.setInput('title', 'Own licenses');
    fixture.componentRef.setInput('emptyText', 'Licenses of suppliers.');
    fixture.detectChanges();
    const page = fixture.nativeElement as HTMLElement;
    expect(text(page.querySelector('.bordered-row-list__empty-text'))).toBe('Licenses of suppliers.');
    expect(page.querySelector('[role=list]')!.childElementCount).toBe(0);
  });

  it('shows the text of an empty list only while the list has no rows', () => {
    const fixture = TestBed.createComponent(LicensesComponent);
    fixture.detectChanges();
    const emptyTextDisplay = () => getComputedStyle((fixture.nativeElement as HTMLElement).querySelector('.bordered-row-list__empty-text')!).display;
    expect(emptyTextDisplay()).toBe('block');
    fixture.componentInstance.licenses.set(['LicenseRef-Supplier']);
    fixture.detectChanges();
    expect(emptyTextDisplay()).toBe('none');
    fixture.componentInstance.licenses.set([]);
    fixture.detectChanges();
    expect(emptyTextDisplay()).toBe('block');
  });
});
