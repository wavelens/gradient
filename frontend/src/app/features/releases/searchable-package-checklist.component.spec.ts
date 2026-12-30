/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { describe, expect, it } from 'vitest';
import { SearchablePackageChecklistComponent } from './searchable-package-checklist.component';

describe('SearchablePackageChecklistComponent', () => {
  it('moves the focus to the search after Show all when the whole list is disabled', async () => {
    const fixture = TestBed.createComponent(SearchablePackageChecklistComponent);
    fixture.componentRef.setInput('packages', Array.from({ length: 12 }, (_, index) => ({ name: `tool-${index}` })));
    fixture.componentRef.setInput('disabled', true);
    document.body.append(fixture.nativeElement);
    await fixture.whenStable();
    const element = fixture.nativeElement as HTMLElement;
    const showAll = [...element.querySelectorAll('button')].find(({ textContent }) => textContent?.includes('Show all 12'))!;
    showAll.focus();
    showAll.click();
    await fixture.whenStable();
    expect(element.querySelectorAll('gr-checkbox')).toHaveLength(12);
    expect(document.activeElement).toBe(element.querySelector('input[type=search]'));
    fixture.nativeElement.remove();
  });
});
