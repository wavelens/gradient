/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { of } from 'rxjs';
import type { AnswersRequest } from '@core/models';
import { NotifyService } from '@core/services/notify.service';
import { provideDelayedLicenseLists } from '@shared/spdx-license-search-box/license-lists-loader.testing';
import { buildAnswerContext, releaseSbomPageTestActions } from '../release-sbom-page-actions.testing';
import { buildPackageDetails, buildSaveAnswersReply } from '../sbom-page.testing';
import { AddPackageDialog } from './add-package-dialog.component';

const { clean, dialog, fieldOf, find, press, settle, type } = releaseSbomPageTestActions;

async function show() {
  const lists = provideDelayedLicenseLists();
  const saveAnswers = vi.fn((_release: string, _answers: AnswersRequest) => of(buildSaveAnswersReply()));
  TestBed.configureTestingModule({ imports: [AddPackageDialog], providers: [{ provide: NotifyService, useValue: { failure: vi.fn() } }] });
  const fixture = TestBed.createComponent(AddPackageDialog);
  fixture.componentRef.setInput('context', buildAnswerContext({}, { saveAnswers }));
  fixture.componentRef.setInput('details', buildPackageDetails('ring@0.17.8'));
  await settle(fixture);
  await type(fixture, fieldOf(dialog()!, 'Name'), 'zlib');
  await type(fixture, fieldOf(dialog()!, 'License'), 'mit');
  const saveButton = () => find(dialog()!, 'Save')!;
  return { fixture, lists, saveAnswers, saveButton };
}

describe('AddPackageDialog', () => {
  afterEach(() => releaseSbomPageTestActions.removeDialogs());

  it('saves by itself after a click on Save while the license lists load', async () => {
    const { fixture, lists, saveAnswers, saveButton } = await show();
    await press(fixture, dialog()!, 'Save');
    expect(saveAnswers).not.toHaveBeenCalled();
    expect(saveButton().getAttribute('aria-busy')).toBe('true');
    lists.arrive();
    await settle(fixture);
    expect(saveAnswers.mock.calls[0][1].answers[0]).toMatchObject({ field: 'added_packages', value: [{ name: 'zlib', license: 'MIT' }] });
  });

  it('names an unknown license once the license lists are loaded', async () => {
    const { fixture, lists, saveAnswers, saveButton } = await show();
    await type(fixture, fieldOf(dialog()!, 'License'), 'unknown');
    dialog()!.querySelector('app-spdx-license-search-box input')!.dispatchEvent(new Event('focusout', { bubbles: true }));
    await press(fixture, dialog()!, 'Save');
    lists.arrive();
    await settle(fixture);
    expect(saveAnswers).not.toHaveBeenCalled();
    expect(saveButton().getAttribute('aria-busy')).toBeNull();
    expect(clean(dialog())).toContain('"unknown" is not a known license');
  });

  it.each([
    ['Cancel', () => find(dialog()!, 'Cancel')!.click()],
    ['Close', () => find(dialog()!, 'Close')!.click()],
    ['Escape', () => document.body.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }))],
  ])('forgets the click on Save after %s, a click after Continue editing saves again', async (_name, leave) => {
    const { fixture, lists, saveAnswers, saveButton } = await show();
    await press(fixture, dialog()!, 'Save');
    leave();
    await settle(fixture);
    expect(clean(dialog())).toContain('Discard changes?');
    await press(fixture, dialog()!, 'Continue editing');
    expect(saveButton().getAttribute('aria-busy')).toBeNull();
    await press(fixture, dialog()!, 'Save');
    leave();
    await settle(fixture);
    lists.arrive();
    await settle(fixture);
    expect(saveAnswers).not.toHaveBeenCalled();
    await press(fixture, dialog()!, 'Continue editing');
    await press(fixture, dialog()!, 'Save');
    expect(saveAnswers).toHaveBeenCalledTimes(1);
  });

  it('saves nothing when the license lists arrive after Discard', async () => {
    const { fixture, lists, saveAnswers } = await show();
    await press(fixture, dialog()!, 'Save');
    find(dialog()!, 'Cancel')!.click();
    fixture.detectChanges();
    find(dialog()!, 'Discard')!.click();
    lists.arrive();
    await settle(fixture);
    expect(dialog()).toBeNull();
    expect(saveAnswers).not.toHaveBeenCalled();
  });
});
