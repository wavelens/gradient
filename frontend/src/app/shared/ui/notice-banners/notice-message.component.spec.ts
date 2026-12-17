/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { NoticeMessageComponent } from './notice-message.component';

function render(text: string): HTMLElement {
  TestBed.configureTestingModule({ imports: [NoticeMessageComponent] });
  const fixture = TestBed.createComponent(NoticeMessageComponent);
  fixture.componentRef.setInput('text', text);
  fixture.detectChanges();
  return fixture.nativeElement as HTMLElement;
}

describe('NoticeMessageComponent', () => {
  it('renders plain text without links', () => {
    const root = render('Builds pause on Saturday.');
    expect(root.textContent).toBe('Builds pause on Saturday.');
    expect(root.querySelector('a')).toBeNull();
  });

  it('turns URLs into links that open in a new tab', () => {
    const root = render('Details at https://status.example.com today.');
    const link = root.querySelector('a');
    expect(link?.getAttribute('href')).toBe('https://status.example.com');
    expect(link?.getAttribute('target')).toBe('_blank');
    expect(link?.getAttribute('rel')).toBe('noopener noreferrer');
    expect(root.textContent).toBe('Details at https://status.example.com today.');
  });
});
