/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { RowListColumnHeadingsComponent } from './row-list-column-headings.component';

describe('gr-row-list-column-headings', () => {
  it('names the columns for everyone and leaves out the details when no list has any', () => {
    const fixture = TestBed.createComponent(RowListColumnHeadingsComponent);
    const host = fixture.nativeElement as HTMLElement;
    const headings = { name: 'Release', source: 'Built from', status: 'Status' };
    fixture.componentRef.setInput('headings', { ...headings, details: 'Details' });
    fixture.detectChanges();
    expect(host.querySelector('[aria-hidden]')).toBeNull();
    expect([...host.querySelectorAll('span')].map((heading) => heading.textContent)).toEqual(['Release', 'Built from', 'Status', 'Details']);

    fixture.componentRef.setInput('headings', headings);
    fixture.detectChanges();
    expect([...host.querySelectorAll('span')].map((heading) => heading.textContent)).toEqual(['Release', 'Built from', 'Status']);
  });
});
