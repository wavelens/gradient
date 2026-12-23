/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { of, throwError } from 'rxjs';
import { ApiError } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { ResetPasswordComponent } from './reset-password.component';

function setup(query: Record<string, string>, auth: object): ComponentFixture<ResetPasswordComponent> {
  TestBed.configureTestingModule({
    imports: [ResetPasswordComponent],
    providers: [
      provideRouter([]),
      { provide: AuthService, useValue: auth },
      { provide: ConfigService, useValue: { logoUrl: null } },
      { provide: ActivatedRoute, useValue: { snapshot: { queryParamMap: convertToParamMap(query) } } },
    ],
  });
  const fixture = TestBed.createComponent(ResetPasswordComponent);
  fixture.detectChanges();
  return fixture;
}

describe('ResetPasswordComponent', () => {
  it('requests a reset link without a token', () => {
    const requestPasswordReset = vi.fn(() => of('ok'));
    const fixture = setup({}, { requestPasswordReset });
    fixture.componentInstance.loginname = ' alice ';
    fixture.componentInstance.submit();
    fixture.detectChanges();
    expect(requestPasswordReset).toHaveBeenCalledWith({ loginname: 'alice' });
    expect(fixture.nativeElement.textContent).toContain('if the account exists');
  });

  it('sets the new password with the token of the link', () => {
    const resetPassword = vi.fn(() => of('ok'));
    const fixture = setup({ token: 'abc' }, { resetPassword });
    fixture.componentInstance.newPassword = 'Str0ng!Secret';
    fixture.componentInstance.submit();
    fixture.detectChanges();
    expect(resetPassword).toHaveBeenCalledWith({ token: 'abc', new_password: 'Str0ng!Secret' });
    expect(fixture.nativeElement.textContent).toContain('Password changed');
  });

  it('shows the refusal of the server and keeps the form', () => {
    const fixture = setup({ token: 'abc' }, { resetPassword: () => throwError(() => new ApiError('Link expired', 400)) });
    fixture.componentInstance.newPassword = 'Str0ng!Secret';
    fixture.componentInstance.submit();
    fixture.detectChanges();
    expect(fixture.nativeElement.textContent).toContain('Link expired');
    expect(fixture.nativeElement.querySelector('form')).not.toBeNull();
  });
});
