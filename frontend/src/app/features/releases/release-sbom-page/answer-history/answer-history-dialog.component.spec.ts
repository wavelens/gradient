/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { type ComponentFixture, TestBed } from '@angular/core/testing';
import { NEVER, Observable, Subject, of, throwError } from 'rxjs';
import type { AnswerGroup, HistoryAnswer } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import type { ReleaseAnswerContext } from '../release-answer-context';
import { buildAnswerContext, releaseSbomPageTestActions } from '../release-sbom-page-actions.testing';
import { buildDefaultSavedAnswerGroup, buildSbomPage } from '../sbom-page.testing';
import { AnswerHistoryDialog } from './answer-history-dialog.component';

const { clean, dialog, find, press, removeDialogs, settle } = releaseSbomPageTestActions;
const all = buildDefaultSavedAnswerGroup({ answer_group_id: 'all' });
const onlyHere = buildDefaultSavedAnswerGroup({
  answer_group_id: 'here', user: 'builder', release_scope: { type: 'this_release_only' },
  answers: [{ package: 'nix:busybox', field: 'included', question: null, value: { type: 'not_part_of_product' }, reason: 'Only for tests' }],
});

async function show(groups: AnswerGroup[] | Observable<never>, fields: Partial<ReleaseAnswerContext> = {}) {
  const api = {
    listAnswerGroupsBefore: vi.fn((_release: string, _before?: string): Observable<AnswerGroup[]> => (Array.isArray(groups) ? of(groups) : groups)),
  };
  const notify = { success: vi.fn(), failure: vi.fn() };
  TestBed.configureTestingModule({ imports: [AnswerHistoryDialog], providers: [{ provide: SbomApiService, useValue: api }, { provide: NotifyService, useValue: notify }] });
  const fixture = TestBed.createComponent(AnswerHistoryDialog);
  const context = buildAnswerContext(fields);
  fixture.componentRef.setInput('context', context);
  fixture.componentRef.setInput('page', buildSbomPage());
  await settle(fixture);
  return { fixture, api, notify, context };
}

async function runChangeMenuEntry(fixture: ComponentFixture<AnswerHistoryDialog>, label: string) {
  const [entry] = fixture.componentInstance.changeMenuEntries();
  expect(entry.label).toBe(label);
  entry.command!();
  await settle(fixture);
}

const rows = () => [...dialog()!.querySelectorAll('li:not(.answers li)')].map((row) => clean(row));

describe('AnswerHistoryDialog', () => {
  afterEach(removeDialogs);

  it('Changes lists answers with All products of this project or Only this release, Undo restores', async () => {
    const { fixture, context, notify } = await show([all, onlyHere]);
    await runChangeMenuEntry(fixture, 'Changes (2)');
    expect(rows()[0]).toContain('License: MIT ring owner, Dec 12, 2026');
    expect(rows()[0]).toContain('All products of this project');
    expect(rows()[1]).toContain('Not part of the product busybox Only for tests builder,');
    expect(rows()[1]).toContain('Only this release');
    await press(fixture, dialog()!, 'Undo License: MIT, ring');
    expect(context.undoSavedAnswersAfterSave).toHaveBeenCalledExactlyOnceWith(all);
    expect(notify.success).toHaveBeenCalledWith('Undone');
    expect(rows()[0]).toMatch(/Undone$/);
    expect(fixture.componentInstance.changeMenuEntries()[0].label).toBe('Changes (1)');
  });

  it('names every release that Undo changes', async () => {
    const later = (belowVersion: string | null, others: (string | null)[]) =>
      ({ ...onlyHere, release_scope: { type: 'this_release_and_later' as const, below_version: belowVersion }, other_releases: others });
    const { fixture } = await show([later(null, []), later('3.0.0', ['3.1.0', null]), { ...onlyHere, other_releases: ['1.2.0'] }]);
    await runChangeMenuEntry(fixture, 'Changes (3)');
    const [open, below, only] = rows();
    expect(open).toContain('This release and later ones');
    expect(below).toContain('This release and later versions below 3.0.0, also 3.1.0 and the next release');
    expect(only).toContain('This release, also 1.2.0');
  });

  it('shows that it loads instead of an empty list before the first answer', async () => {
    const { fixture } = await show(NEVER);
    fixture.componentInstance['visible'].set(true);
    await settle(fixture);
    expect(clean(dialog())).toContain('Loading');
    expect(clean(dialog())).not.toContain('No changes');
  });

  it('one row and one Undo for 12 answers saved together', async () => {
    const answers = Array.from({ length: 12 }, (_, index): HistoryAnswer => ({ ...all.answers[0], package: `cargo:crate-${index}` }));
    const { fixture } = await show([{ ...all, answers }]);
    await runChangeMenuEntry(fixture, 'Changes (1)');
    expect(rows()).toHaveLength(1);
    expect(rows()[0]).toContain('License: MIT crate-0, crate-1 and 10 more');
    expect([...dialog()!.querySelectorAll('button')].filter((button) => clean(button) === 'Undo')).toHaveLength(1);
    const details = dialog()!.querySelector('details')!;
    expect(details.querySelectorAll('li')).toHaveLength(0);
    details.open = true;
    details.dispatchEvent(new Event('toggle'));
    await settle(fixture);
    expect(details.querySelectorAll('li')).toHaveLength(12);
  });

  it('a viewer sees the changes without Undo', async () => {
    const { fixture } = await show([all], { canEdit: false });
    await runChangeMenuEntry(fixture, 'Changes (1)');
    expect(rows()[0]).toContain('License: MIT');
    expect(clean(dialog())).not.toContain('Undo');
  });

  it('names who undid an answer and does not count it', async () => {
    const { fixture } = await show([{ ...all, undone_by: 'builder', undone_at: '2026-12-13T10:00:00' }, onlyHere]);
    await runChangeMenuEntry(fixture, 'Changes (1)');
    expect(rows()[0]).toContain('Undone by builder');
  });

  it('shows only the dates of answers without a user name', async () => {
    const undone = { ...onlyHere, user: null, undone_by: null, undone_at: '2026-12-13T10:00:00' };
    const { fixture } = await show([{ ...all, user: null }, undone]);
    await runChangeMenuEntry(fixture, 'Changes (1)');
    expect(rows().join()).not.toContain('null');
    for (const saved of dialog()!.querySelectorAll('.saved > span:first-child')) expect(clean(saved)).not.toMatch(/^,/);
    expect(rows()[1]).toContain('Undone');
    expect(rows()[1]).not.toContain('Undone by');
  });

  it('has no menu entry before the first change', async () => {
    const { fixture } = await show([]);
    expect(fixture.componentInstance.changeMenuEntries()).toEqual([]);
  });

  it('two clicks on Undo send one request', async () => {
    const undo = vi.fn(() => NEVER);
    const { fixture } = await show([all, onlyHere], { undoSavedAnswersAfterSave: undo });
    await runChangeMenuEntry(fixture, 'Changes (2)');
    const button = find(dialog()!, 'Undo License: MIT, ring')!;
    button.click();
    button.click();
    find(dialog()!, 'Undo Not part of the product, busybox')!.click();
    expect(undo).toHaveBeenCalledTimes(1);
  });

  it('a refused Undo names the reason and loads the list again', async () => {
    const { fixture, api } = await show([all], { undoSavedAnswersAfterSave: () => throwError(() => new ApiError('This answer was undone already.', 409)) });
    await runChangeMenuEntry(fixture, 'Changes (1)');
    await press(fixture, dialog()!, 'Undo License: MIT, ring');
    expect(clean(dialog())).toContain('This answer was undone already.');
    expect(api.listAnswerGroupsBefore).toHaveBeenCalledTimes(2);
  });

  it('an Undo refused after a change of somebody else keeps Undo and says so', async () => {
    const { fixture } = await show([all], { undoSavedAnswersAfterSave: () => throwError(() => new ApiError('Load the page again.', 409, 'release_changed_meanwhile')) });
    await runChangeMenuEntry(fixture, 'Changes (1)');
    await press(fixture, dialog()!, 'Undo License: MIT, ring');
    expect(clean(dialog())).toContain('Another person or a newer build changed this release.');
    expect(clean(dialog())).not.toContain('Load the page again.');
    expect([...dialog()!.querySelectorAll('button')].filter((button) => clean(button) === 'Undo')).toHaveLength(1);
  });

  it('a failed Undo is named after the page is left', async () => {
    const undone = new Subject<never>();
    const { fixture, notify } = await show([all], { undoSavedAnswersAfterSave: () => undone });
    await runChangeMenuEntry(fixture, 'Changes (1)');
    await press(fixture, dialog()!, 'Undo License: MIT, ring');
    fixture.destroy();
    const error = new ApiError('Database is down', 500);
    undone.error(error);
    expect(notify.failure).toHaveBeenCalledExactlyOnceWith('Failed to undo the answer', error);
  });

  it('Load older adds the next page', async () => {
    const page = Array.from({ length: 200 }, (_, index) => ({ ...all, answer_group_id: `g${index}` }));
    const { fixture, api } = await show(page);
    api.listAnswerGroupsBefore.mockReturnValue(of([onlyHere]));
    await runChangeMenuEntry(fixture, 'Changes (200+)');
    await press(fixture, dialog()!, 'Load older');
    expect(api.listAnswerGroupsBefore).toHaveBeenLastCalledWith('r1', 'g199');
    expect(rows()).toHaveLength(201);
    expect(fixture.componentInstance.changeMenuEntries()[0].label).toBe('Changes (201)');
    expect(find(dialog()!, 'Load older')).toBeUndefined();
  });

  it('a failed load can be tried again', async () => {
    const { fixture, api } = await show(throwError(() => new ApiError('Busy', 500)));
    await runChangeMenuEntry(fixture, 'Changes');
    expect(clean(dialog())).toContain('Failed to load the changes');
    api.listAnswerGroupsBefore.mockReturnValue(of([all]));
    await press(fixture, dialog()!, 'Try Again');
    expect(rows()).toHaveLength(1);
  });
});
