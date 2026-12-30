/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { BorderedRowListComponent } from './bordered-row-list.component';
import { EntryRowComponent } from './entry-row.component';

@Component({
  standalone: true,
  imports: [BorderedRowListComponent, EntryRowComponent],
  template: `
    <gr-bordered-row-list title="gateway">
      <gr-entry-row [link]="['/release', 1]">
        2.4.0
        <button slot="menu">Menu</button>
        <button slot="action">Fix</button>
        <span slot="description">Reason</span>
        <span slot="source">v2.4.0</span>
        <span slot="date-detail">SBOM 2</span>
        <span slot="date">Dec 12</span>
        <span slot="status">Failed</span>
      </gr-entry-row>
      <gr-entry-row>1.0.0</gr-entry-row>
    </gr-bordered-row-list>
  `,
})
class HostComponent {}

function renderRows(): HTMLElement[] {
  TestBed.configureTestingModule({ providers: [provideRouter([])] });
  const fixture = TestBed.createComponent(HostComponent);
  fixture.detectChanges();
  return [...(fixture.nativeElement as HTMLElement).querySelectorAll<HTMLElement>('gr-entry-row')];
}

const wrappers = ['content', 'name-status', 'details', 'date-message', 'date-group'];
const partName = (part: Element) => part.className.replace('entry-row__', '');
const parts = (row: HTMLElement) => [...row.querySelectorAll('[class^="entry-row__"]')]
  .filter((part) => !wrappers.includes(partName(part)) && partName(part) !== 'link')
  .map((part) => [partName(part), part.textContent!.trim()]);

describe('gr-entry-row', () => {
  it('puts every slot into its own part and the menu last', () => {
    expect(parts(renderRows()[0])).toEqual([
      ['name', '2.4.0'], ['status', 'Failed'], ['source', 'v2.4.0'], ['date', 'Dec 12'], ['date-detail', 'SBOM 2'],
      ['description', 'Reason'], ['action', 'Fix'], ['menu', 'Menu'],
    ]);
  });

  it('leaves unused parts empty, because the layout depends on it', () => {
    const [, plain] = renderRows();
    expect([...plain.querySelectorAll('[class^="entry-row__"]:empty')].map(partName))
      .toEqual(['status', 'source', 'date', 'date-detail', 'description', 'action', 'menu']);
  });

  it('is a list item and has a link only when one is given', () => {
    const [linked, plain] = renderRows();
    expect(linked.getAttribute('role')).toBe('listitem');
    expect(linked.querySelector('a')!.getAttribute('href')).toBe('/release/1');
    expect(plain.querySelector('a')).toBeNull();
    expect(plain.textContent!.trim()).toBe('1.0.0');
  });
});
