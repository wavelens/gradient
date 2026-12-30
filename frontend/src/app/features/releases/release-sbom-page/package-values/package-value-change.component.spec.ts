/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { NEVER, Observable, Subject, of, throwError } from 'rxjs';
import type { AnswersRequest, SaveAnswersResponse } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { ConfigService } from '@core/services/config.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { buildAnswerContext, releaseSbomPageTestActions } from '../release-sbom-page-actions.testing';
import { buildPackageDetails, buildPackageRow, buildSaveAnswersReply, buildSbomPage } from '../sbom-page.testing';
import { PackageValueChangeComponent } from './package-value-change.component';
import { buildValueChangeQuestion } from './value-change-question';

const { clean, fieldOf, press, settle, type } = releaseSbomPageTestActions;
const details = buildPackageDetails('ring@0.17.8');
const reply = buildSaveAnswersReply();

async function show(field: 'purl' | 'name', saved: Observable<SaveAnswersResponse> = of(reply)) {
  const saveAnswers = vi.fn((_release: string, _answers: AnswersRequest) => saved);
  const notify = { failure: vi.fn() };
  TestBed.configureTestingModule({
    imports: [PackageValueChangeComponent],
    providers: [
      provideRouter([]),
      { provide: SbomApiService, useValue: { saveAnswers, getReleasePackage: () => of(details), undoAnswers: () => of(reply) } },
      { provide: ConfigService, useValue: {} },
      { provide: NotifyService, useValue: notify },
    ],
  });
  const fixture = TestBed.createComponent(PackageValueChangeComponent);
  const context = buildAnswerContext({}, { saveAnswers });
  const closed = vi.fn();
  fixture.componentRef.setInput('context', context);
  fixture.componentRef.setInput('page', buildSbomPage({ packages: [buildPackageRow('ring@0.17.8')] }));
  fixture.componentRef.setInput('change', buildValueChangeQuestion(details, field, null, context.nameOf));
  fixture.componentInstance.closed.subscribe(closed);
  await settle(fixture);
  return { fixture, context, notify, closed, saveAnswers, element: fixture.nativeElement as HTMLElement };
}

describe('PackageValueChangeComponent', () => {
  it('names the field, checks its format and saves for all products of the project', async () => {
    const { fixture, element, context, closed, saveAnswers } = await show('purl');
    expect(clean(element)).toContain('Save All products of this project');
    await type(fixture, fieldOf(element, 'Package URL'), 'ring');
    await press(fixture, element, 'Save');
    expect(clean(element.querySelector('[role=alert]'))).toBe('A package URL starts with pkg:');
    await type(fixture, fieldOf(element, 'Package URL'), 'pkg:cargo/ring@0.17.8');
    await press(fixture, element, 'Save');
    expect(saveAnswers.mock.calls[0][1].answers).toEqual([{ package: 'ring@0.17.8', field: 'purl', question: null, value: 'pkg:cargo/ring@0.17.8' }]);
    expect(context.showAnswerSaved).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ reply }), [expect.objectContaining({ package: 'ring@0.17.8', field: 'purl' })]);
    expect(closed).toHaveBeenCalledTimes(1);
  });

  it('keeps the typed value until it is saved or cancelled', async () => {
    const { fixture, element, context, closed } = await show('name');
    await type(fixture, fieldOf(element, 'Name'), 'ring-fork');
    expect([...context.unsavedValueDrafts().values()].map(({ draft }) => draft.version)).toEqual(['ring-fork']);
    await press(fixture, element, 'Back');
    expect(context.unsavedValueDrafts().size).toBe(0);
    expect(closed).toHaveBeenCalled();
  });

  it('keeps the input after a change of another person', async () => {
    const { fixture, element, closed } = await show('name', throwError(() => new ApiError('Another build', 409, 'release_changed_meanwhile')));
    await type(fixture, fieldOf(element, 'Name'), 'ring-fork');
    await press(fixture, element, 'Save');
    expect(clean(element.querySelector('[role=alert]'))).toContain('changed this release');
    expect(fieldOf(element, 'Name')!.value).toBe('ring-fork');

    expect(closed).not.toHaveBeenCalled();
  });

  it('saves only once while a save is running', async () => {
    const { fixture, element, saveAnswers } = await show('name', NEVER);
    await press(fixture, element, 'Save');
    element.querySelector('form')!.dispatchEvent(new Event('submit'));
    await settle(fixture);
    expect(saveAnswers).toHaveBeenCalledTimes(1);
  });

  it('a failed save is named after the user went to another value', async () => {
    const saved = new Subject<SaveAnswersResponse>();
    const { fixture, element, context, notify, closed } = await show('name', saved);
    await type(fixture, fieldOf(element, 'Name'), 'ring-fork');
    await press(fixture, element, 'Save');
    fixture.componentRef.setInput('change', buildValueChangeQuestion(details, 'purl', null, context.nameOf));
    await settle(fixture);
    const error = new ApiError('Database is down', 500);
    saved.error(error);
    await settle(fixture);
    expect(notify.failure).toHaveBeenCalledExactlyOnceWith('Failed to save the answer for ring', error);
    expect(clean(element.querySelector('[role=alert]'))).toBe('');
    expect([...context.unsavedValueDrafts().values()].map(({ draft }) => draft.version)).toEqual(['ring-fork']);
    expect(closed).not.toHaveBeenCalled();
  });
});
