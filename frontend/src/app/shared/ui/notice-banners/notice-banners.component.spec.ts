/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { of } from 'rxjs';
import type { NoticeResponse, NoticeScopeRef } from '@core/models';
import { NoticeService } from '@core/services/notice.service';
import { NoticeBannersComponent } from './notice-banners.component';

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
    imports: [NoticeBannersComponent],
    providers: [{ provide: NoticeService, useValue: service }],
  });
  const fixture = TestBed.createComponent(NoticeBannersComponent);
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

describe('NoticeBannersComponent', () => {
  it('loads the shown notices of its scope and renders nothing without notices', () => {
    const { root, service } = render([]);
    expect(service.active).toHaveBeenCalledWith({ kind: 'project', name: 'p' });
    expect(root.querySelector('section')).toBeNull();
  });

  it('shows notices of every level without a close button', () => {
    const { root, titles, closeButtons } = render([
      notice({ id: 'n1', level: 'urgent', title: 'Outage' }),
      notice({ id: 'n2', scope: 'server', level: 'info', title: 'Upgrade' }),
      notice({ id: 'n3', level: 'warning', title: 'Slow builds' }),
    ]);
    expect(titles()).toEqual(['Outage', 'Upgrade', 'Slow builds']);
    expect(root.querySelector('.message-banner')?.getAttribute('role')).toBe('alert');
    expect(root.textContent).toContain('Urgent notice.');
    expect(closeButtons()).toHaveLength(0);
  });

  it('turns web addresses in the message into links', () => {
    const { root } = render([notice({ message: 'Status: https://status.example.com/now.' })]);
    const link = root.querySelector<HTMLAnchorElement>('.notice-message a');
    expect(link?.getAttribute('href')).toBe('https://status.example.com/now');
    expect(link?.rel).toBe('noopener noreferrer');
    expect(root.querySelector('.notice-message')?.textContent).toBe('Status: https://status.example.com/now.');
  });

  it('marks a server notice on a project page and names its end', () => {
    const { root } = render([notice({ scope: 'server', level: 'urgent', show_until: '2026-12-06T16:00:00' })]);
    expect(root.querySelector('.notice-meta')?.textContent).toContain('Notice for the whole server · until Dec');
  });
});
