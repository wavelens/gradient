/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injector, runInInjectionContext } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { EMPTY, Observable, firstValueFrom, isObservable } from 'rxjs';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import { SettingsFormGuard, dialogFormChangesSinceOpen, unsavedChanges } from './unsaved-changes';

function setup(answer: 'leave' | 'stay', hasUnsavedDialogInput?: () => boolean) {
  const confirm = vi.fn((request: ConfirmRequest) => (answer === 'leave' ? request.action() : EMPTY));
  TestBed.configureTestingModule({ providers: [{ provide: ConfirmService, useValue: { confirm } }] });
  const form = { name: 'Acme' };
  const tracker = runInInjectionContext(TestBed.inject(Injector), () => unsavedChanges(() => form, 'Project settings', hasUnsavedDialogInput));
  return { form, tracker, confirm };
}

describe('unsavedChanges', () => {
  it('lets the user leave freely before loading and when nothing changed', () => {
    const { tracker, confirm } = setup('stay');
    expect(tracker.canLeave()).toBe(true);
    tracker.mark();
    expect(tracker.changed()).toBe(false);
    expect(tracker.canLeave()).toBe(true);
    expect(confirm).not.toHaveBeenCalled();
  });

  it('asks before leaving with edits and stays when the user cancels', async () => {
    const { form, tracker, confirm } = setup('stay');
    tracker.mark();
    form.name = 'Acme Corp';
    expect(tracker.changed()).toBe(true);
    const answer = tracker.canLeave();
    expect(isObservable(answer)).toBe(true);
    expect(await firstValueFrom(answer as Observable<boolean>)).toBe(false);
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ target: 'Project settings' }));
  });

  it('leaves when the user confirms', async () => {
    const { form, tracker } = setup('leave');
    tracker.mark();
    form.name = 'Acme Corp';
    expect(await firstValueFrom(tracker.canLeave() as Observable<boolean>)).toBe(true);
  });

  it.each([['leave', true], ['stay', false]] as const)('asks once before a sign-out drops edits (%s)', async (answer, expected) => {
    const { form, tracker, confirm } = setup(answer);
    const forms = TestBed.inject(SettingsFormGuard);
    tracker.mark();
    expect(await firstValueFrom(forms.confirmUnsavedChanges())).toBe(true);
    expect(confirm).not.toHaveBeenCalled();
    form.name = 'Acme Corp';
    expect(await firstValueFrom(forms.confirmUnsavedChanges())).toBe(expected);
    expect(confirm).toHaveBeenCalledTimes(1);
  });

  it('counts a save as the new baseline', () => {
    const { form, tracker } = setup('stay');
    tracker.mark();
    form.name = 'Acme Corp';
    tracker.mark();
    expect(tracker.changed()).toBe(false);
  });

  it('holds the browser tab open only while edits are unsaved', () => {
    const { form, tracker } = setup('stay');
    tracker.mark();
    const clean = new Event('beforeunload', { cancelable: true });
    window.dispatchEvent(clean);
    expect(clean.defaultPrevented).toBe(false);
    form.name = 'Acme Corp';
    const dirty = new Event('beforeunload', { cancelable: true });
    window.dispatchEvent(dirty);
    expect(dirty.defaultPrevented).toBe(true);
  });
});

describe('unsavedChanges with input in a dialog of the page', () => {
  it('asks before leaving, reload and sign-out although the form has no edits', async () => {
    let typed = false;
    const { tracker, confirm } = setup('stay', () => typed);
    tracker.mark();
    expect(tracker.canLeave()).toBe(true);
    typed = true;
    expect(tracker.changed()).toBe(false);
    expect(tracker.hasUnsavedInput()).toBe(true);
    expect(await firstValueFrom(tracker.canLeave() as Observable<boolean>)).toBe(false);
    const reload = new Event('beforeunload', { cancelable: true });
    window.dispatchEvent(reload);
    expect(reload.defaultPrevented).toBe(true);
    expect(await firstValueFrom(TestBed.inject(SettingsFormGuard).confirmUnsavedChanges())).toBe(false);
    expect(confirm).toHaveBeenCalledTimes(2);
  });
});

describe('dialogFormChangesSinceOpen', () => {
  it('reports a change only after the dialog opened and while the form differs from that moment', () => {
    let name = '';
    const form = dialogFormChangesSinceOpen(() => ({ name }));
    name = 'typed before open';
    expect(form.changed()).toBe(false);
    form.mark();
    expect(form.changed()).toBe(false);
    name = 'Acme';
    expect(form.changed()).toBe(true);
    name = 'typed before open';
    expect(form.changed()).toBe(false);
  });
});
