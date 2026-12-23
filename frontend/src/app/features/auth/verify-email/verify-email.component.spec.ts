/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { type Observable, of, throwError } from 'rxjs';
import { ApiError } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { VerifyEmailComponent } from './verify-email.component';

function setup(answer: Observable<unknown>) {
  const verifyEmail = vi.fn(() => answer);
  TestBed.configureTestingModule({
    imports: [VerifyEmailComponent],
    providers: [
      provideRouter([]),
      { provide: AuthService, useValue: { verifyEmail } },
      { provide: ConfigService, useValue: { logoUrl: null } },
      { provide: ActivatedRoute, useValue: { snapshot: { queryParamMap: convertToParamMap({ token: 'abc' }) } } },
    ],
  });
  const fixture = TestBed.createComponent(VerifyEmailComponent);
  fixture.detectChanges();
  return { root: fixture.nativeElement as HTMLElement, verifyEmail };
}

describe('VerifyEmailComponent', () => {
  it('sends the token of the link and leads to the sign-in page', () => {
    const { root, verifyEmail } = setup(of('Email verified successfully'));
    expect(verifyEmail).toHaveBeenCalledWith('abc');
    expect(root.textContent).toContain('Email address verified.');
    expect(root.querySelector('a')?.getAttribute('href')).toBe('/account/login');
  });

  it('shows why the link was refused and where to get a new email', () => {
    const { root } = setup(throwError(() => new ApiError('Verification token has expired', 400)));
    expect(root.textContent).toContain('Verification token has expired');
    expect(root.querySelector('a')?.textContent).toContain('Sign In to Get a New Email');
  });
});
