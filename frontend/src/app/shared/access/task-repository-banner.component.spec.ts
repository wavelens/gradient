/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { AccessState } from '@core/models/access.model';
import { accessDisabledReason, MANAGED_ITEM_DISABLED_REASON } from './managed-disable.directive';
import { TaskRepositoryBannerComponent, disableFileTaskEditing } from './task-repository-banner.component';

const editor: AccessState = { managed: false, canEdit: true, canTrigger: true };

function render(task: { source_repository?: string | null; active?: boolean } = {}, page = 'general', access = editor): HTMLElement {
  TestBed.configureTestingModule({ imports: [TaskRepositoryBannerComponent], providers: [provideRouter([])] });
  const fixture = TestBed.createComponent(TaskRepositoryBannerComponent);
  fixture.componentRef.setInput('projectUrlName', 'acme');
  fixture.componentRef.setInput('page', page);
  fixture.componentRef.setInput('access', access);
  fixture.componentRef.setInput('task', { source_repository: 'r1', active: true, repository: 'https://github.com/acme/web', ...task });
  fixture.detectChanges();
  return fixture.nativeElement as HTMLElement;
}

describe('TaskRepositoryBannerComponent', () => {
  it('names the repository and links to its page', () => {
    const el = render();
    expect(el.textContent).toContain('gradient.toml');
    expect(el.querySelector('a[href="/project/acme/repositories/r1"]')?.textContent).toBe('acme/web');
  });

  it.each([
    { page: 'general', advice: 'All other settings stay editable here' },
    { page: 'triggers', advice: 'only POST request triggers here' },
    { page: 'repository', advice: 'one connection to a Git host' },
  ])('tells an editor what the $page page can change', ({ page, advice }) => {
    expect(render({}, page).textContent).toContain(advice);
  });

  it.each([{ canEdit: false }, { managed: true }])('names no editable setting without write access: %o', (access) => {
    expect(render({}, 'general', { ...editor, ...access }).textContent).not.toContain('editable');
  });

  it('explains an inactive task whose table is missing in the file', () => {
    const text = render({ active: false }).textContent;
    expect(text).toContain('No longer in gradient.toml');
    expect(text).toContain('delete this inactive task on the General page');
    TestBed.resetTestingModule();
    expect(render({ active: false }, 'general', { ...editor, canEdit: false }).textContent).not.toContain('delete this');
  });

  it('shows nothing for a task without a definition in a repository', () => {
    expect(render({ source_repository: null }).textContent?.trim()).toBe('');
  });
});

describe('disableFileTaskEditing', () => {
  it('locks editing with a reason that points to the file', () => {
    const access = disableFileTaskEditing(editor, true);
    expect(access).toEqual({ ...editor, canEdit: false, definedInRepo: true });
    expect(accessDisabledReason(access)).toContain('gradient.toml');
  });

  it('keeps the reason of the state file and the access to other tasks', () => {
    expect(accessDisabledReason(disableFileTaskEditing({ ...editor, managed: true }, true))).toBe(MANAGED_ITEM_DISABLED_REASON);
    expect(disableFileTaskEditing(editor, false)).toBe(editor);
  });
});
