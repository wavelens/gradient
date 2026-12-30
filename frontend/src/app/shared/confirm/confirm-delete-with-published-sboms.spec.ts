/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { Observable, of, throwError } from 'rxjs';
import { ApiError } from '@core/services/api.service';
import { confirmDeleteWithPublishedSboms } from './confirm-delete-with-published-sboms';
import { ConfirmDialogComponent } from './confirm-dialog.component';
import { ConfirmService } from './confirm.service';

const hasPublished = (count: number) => new ApiError('Published SBOMs exist', 409, undefined, undefined, undefined, count);

describe('confirmDeleteWithPublishedSboms', () => {
  function setup(kind: 'task' | 'project', remove: (publishedSbomCount: number) => Observable<unknown>) {
    TestBed.configureTestingModule({ imports: [ConfirmDialogComponent] });
    const fixture = TestBed.createComponent(ConfirmDialogComponent);
    fixture.detectChanges();
    const deleted = vi.fn();
    const request = { title: `Delete ${kind}`, target: 'Demo (demo)', consequence: 'Everything disappears.', confirmLabel: 'Delete', failure: 'Failed to delete.' };
    confirmDeleteWithPublishedSboms(TestBed.inject(ConfirmService), kind, request, remove).subscribe(deleted);
    fixture.detectChanges();
    const panel = () => document.querySelector<HTMLElement>('.gr-dialog');
    const click = async (label: string) => {
      Array.from(panel()!.querySelectorAll<HTMLButtonElement>('button')).find((button) => button.querySelector('.gr-button__label')?.textContent === label)!.click();
      fixture.detectChanges();
      await fixture.whenStable();
      fixture.detectChanges();
    };
    const tick = async () => {
      panel()!.querySelector<HTMLInputElement>('input[type=checkbox]')!.click();
      fixture.detectChanges();
      await fixture.whenStable();
      fixture.detectChanges();
    };
    return { deleted, panel, click, tick };
  }

  it.each(['task', 'project'] as const)('a second dialog names 2 published SBOMs and the box Delete them too is required (%s)', async (kind) => {
    const remove = vi.fn((publishedSbomCount: number): Observable<unknown> => (publishedSbomCount ? of('ok') : throwError(() => hasPublished(2))));
    const { deleted, panel, click, tick } = setup(kind, remove);
    expect(panel()!.querySelector('input[type=checkbox]')).toBeNull();
    await click('Delete');
    expect(panel()!.textContent).toContain(`Customers can download the 2 published SBOMs for this ${kind}.`);
    expect(panel()!.textContent).toContain('Demo (demo)');
    expect(panel()!.textContent).toContain('Delete them too');
    await click('Delete');
    expect(remove.mock.calls).toEqual([[0]]);
    expect(deleted).not.toHaveBeenCalled();
    await tick();
    await click('Delete');
    expect(remove.mock.calls).toEqual([[0], [2]]);
    expect(deleted).toHaveBeenCalledOnce();
    expect(panel()).toBeNull();
  });

  it('deletes at once when nothing is published', async () => {
    const remove = vi.fn(() => of('ok'));
    const { deleted, panel, click } = setup('task', remove);
    await click('Delete');
    expect(remove).toHaveBeenCalledExactlyOnceWith(0);
    expect(deleted).toHaveBeenCalledOnce();
    expect(panel()).toBeNull();
  });

  it('stays open with the reason when the server refuses either request', async () => {
    const refused = throwError(() => new ApiError('An evaluation is running', 409));
    const first = setup('task', () => refused);
    await first.click('Delete');
    expect(first.panel()!.textContent).toContain('An evaluation is running');
    await first.click('Cancel');
    TestBed.resetTestingModule();
    const second = setup('task', (publishedSbomCount) => (publishedSbomCount ? refused : throwError(() => hasPublished(1))));
    await second.click('Delete');
    expect(second.panel()!.textContent).toContain('the 1 published SBOM for this task');
    expect(second.panel()!.textContent).toContain('Delete it too');
    await second.tick();
    await second.click('Delete');
    expect(second.panel()!.textContent).toContain('An evaluation is running');
    expect(second.deleted).not.toHaveBeenCalled();
  });

  it.each(['task', 'project'] as const)('names the missing permission when only published SBOMs block the deletion (%s)', async (kind) => {
    const message = 'Requests to this project need the "editProducts" permission.';
    const { deleted, panel, click } = setup(kind, () => throwError(() => new ApiError(message, 403, undefined, undefined, undefined, undefined, ['editProducts'])));
    await click('Delete');
    expect(panel()!.textContent).toContain(`This ${kind} has published SBOMs. Only members with the permission "edit products" can delete them. Ask an admin of this project.`);
    expect(panel()!.textContent).not.toContain('editProducts');
    expect(panel()!.querySelector('input[type=checkbox]')).toBeNull();
    expect(deleted).not.toHaveBeenCalled();
  });

  it('keeps the server text when another permission is missing', async () => {
    const { panel, click } = setup('task', () => throwError(() => new ApiError('No access', 403, undefined, undefined, undefined, undefined, ['deleteTask'])));
    await click('Delete');
    expect(panel()!.textContent).toContain('No access');
  });

  it('shows the new number and asks again when another number exists meanwhile', async () => {
    const remove = vi.fn((publishedSbomCount: number): Observable<unknown> => (publishedSbomCount === 3 ? of('ok') : throwError(() => hasPublished(publishedSbomCount ? 3 : 2))));
    const { deleted, panel, click, tick } = setup('project', remove);
    await click('Delete');
    await tick();
    await click('Delete');
    expect(panel()!.textContent).toContain('the 3 published SBOMs for this project');
    expect(panel()!.querySelector<HTMLInputElement>('input[type=checkbox]')!.checked).toBe(false);
    await click('Delete');
    expect(remove.mock.calls).toEqual([[0], [2]]);
    expect(deleted).not.toHaveBeenCalled();
    await tick();
    await click('Delete');
    expect(remove.mock.calls).toEqual([[0], [2], [3]]);
    expect(deleted).toHaveBeenCalledOnce();
    expect(panel()).toBeNull();
  });

  it('deletes nothing when the second dialog is cancelled', async () => {
    const remove = vi.fn(() => throwError(() => hasPublished(2)));
    const { deleted, click, panel } = setup('task', remove);
    await click('Delete');
    await click('Cancel');
    expect(remove).toHaveBeenCalledOnce();
    expect(deleted).not.toHaveBeenCalled();
    expect(panel()).toBeNull();
  });
});
