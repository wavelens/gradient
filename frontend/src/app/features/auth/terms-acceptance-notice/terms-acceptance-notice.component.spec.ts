/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ConfigService } from '@core/services/config.service';
import { TermsAcceptanceNoticeComponent } from './terms-acceptance-notice.component';

function render(legal: Partial<ConfigService>): HTMLElement {
  TestBed.configureTestingModule({
    imports: [TermsAcceptanceNoticeComponent],
    providers: [
      {
        provide: ConfigService,
        useValue: { termsOfUseUrl: null, privacyPolicyUrl: null, ...legal },
      },
    ],
  });
  const fixture = TestBed.createComponent(TermsAcceptanceNoticeComponent);
  fixture.detectChanges();
  return fixture.nativeElement;
}

const hrefs = (root: HTMLElement) => Array.from(root.querySelectorAll('a')).map((a) => a.getAttribute('href'));

describe('TermsAcceptanceNoticeComponent', () => {
  it('links the terms of use and the privacy policy in one sentence', () => {
    const root = render({ termsOfUseUrl: 'https://example.org/terms', privacyPolicyUrl: 'https://example.org/privacy' });
    expect(hrefs(root)).toEqual(['https://example.org/terms', 'https://example.org/privacy']);
    expect(root.querySelectorAll('p')).toHaveLength(1);
  });

  it('omits the privacy policy link when it is not configured', () => {
    const root = render({ termsOfUseUrl: 'https://example.org/terms' });
    expect(hrefs(root)).toEqual(['https://example.org/terms']);
    expect(root.textContent).not.toContain('Privacy Policy');
  });

  it('renders nothing without terms of use', () => {
    const root = render({ privacyPolicyUrl: 'https://example.org/privacy' });
    expect(root.textContent?.trim()).toBe('');
  });
});
