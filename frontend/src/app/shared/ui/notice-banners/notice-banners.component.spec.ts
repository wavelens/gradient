/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { of } from 'rxjs';
import type { NoticeResponse, NoticeScopeRef } from '@core/models';
import { NoticeService } from '@core/services/notice.service';
import { DismissibleNoticeBannersComponent } from './dismissible-notice-banners.component';

const notice = (fields: Partial<NoticeResponse>): NoticeResponse => ({
  id: 'n1',
  scope: 'project',
  level: 'info',
  title: 'Maintenance on Saturday',
  message: '',
  show_from: '2026-12-01T10:00:00',
  show_until: null,
  created_by: 'admin',
  created_at: '2026-12-01T10:00:00',
  updated_at: '2026-12-01T10:00:00',
  ...fields,
});

function render(notices: NoticeResponse[], scope: NoticeScopeRef = { kind: 'project', name: 'p' }) {
  const service = { active: vi.fn(() => of(notices)) };
  TestBed.configureTestingModule({
    imports: [DismissibleNoticeBannersComponent],
    providers: [{ provide: NoticeService, useValue: service }],
  });
  const fixture = TestBed.createComponent(DismissibleNoticeBannersComponent);
  fixture.componentRef.setInput('scope', scope);
  fixture.detectChanges();
  const root = fixture.nativeElement as HTMLElement;
  return {
    fixture,
    root,
    service,
    titles: () => Array.from(root.querySelectorAll('.message-banner__heading')).map((heading) => heading.textContent?.trim()),
    closeButtons: () => Array.from(root.querySelectorAll<HTMLButtonElement>('.message-banner__close')),
  };
}

describe('DismissibleNoticeBannersComponent', () => {
  beforeEach(() => localStorage.clear());

  it('loads the shown notices of its scope and renders nothing without notices', () => {
    const { root, service } = render([]);
    expect(service.active).toHaveBeenCalledWith({ kind: 'project', name: 'p' });
    expect(root.querySelector('section')).toBeNull();
  });

  it('shows an urgent notice as an alert without a close button', () => {
    const { root, closeButtons } = render([notice({ level: 'urgent', title: 'Outage' })]);
    expect(root.querySelector('.message-banner')?.getAttribute('role')).toBe('alert');
    expect(root.textContent).toContain('Urgent notice.');
    expect(closeButtons()).toHaveLength(0);
  });

  it('keeps a dismissed notice hidden until its author edits it', () => {
    const first = render([notice({ title: 'Info' })]);
    first.closeButtons()[0].click();
    first.fixture.detectChanges();
    expect(first.titles()).toEqual([]);

    TestBed.resetTestingModule();
    expect(render([notice({ title: 'Info' })]).titles()).toEqual([]);

    TestBed.resetTestingModule();
    expect(render([notice({ title: 'Info', updated_at: '2026-12-02T08:00:00' })]).titles()).toEqual(['Info']);
  });

  it('marks a server notice on a project page and names its end', () => {
    const { root } = render([notice({ scope: 'server', level: 'urgent', show_until: '2026-12-06T16:00:00' })]);
    expect(root.querySelector('.notice-meta')?.textContent).toContain('Notice for the whole server · until Dec');
  });
});
