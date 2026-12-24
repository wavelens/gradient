/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { AuthService } from '@core/services/auth.service';
import { NonMemberBannerComponent } from './non-member-banner.component';

function bannerText(superuser: boolean, isPublic: boolean, isMember: boolean): string {
  TestBed.resetTestingModule();
  TestBed.configureTestingModule({
    imports: [NonMemberBannerComponent],
    providers: [{ provide: AuthService, useValue: { user: () => ({ superuser }) } }],
  });
  const fixture = TestBed.createComponent(NonMemberBannerComponent);
  fixture.componentRef.setInput('kind', 'project');
  fixture.componentRef.setInput('isPublic', isPublic);
  fixture.componentRef.setInput('isMember', isMember);
  fixture.detectChanges();
  return (fixture.nativeElement as HTMLElement).textContent?.trim() ?? '';
}

describe('NonMemberBannerComponent', () => {
  it('tells only a superuser without a role that the project is private', () => {
    expect(bannerText(true, false, false)).toContain('not a member of this private project');
    expect(bannerText(true, false, true)).toBe('');
    expect(bannerText(true, true, false)).toBe('');
    expect(bannerText(false, false, false)).toBe('');
  });
});
