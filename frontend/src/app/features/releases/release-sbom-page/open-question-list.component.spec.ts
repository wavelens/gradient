/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { OpenQuestionListComponent } from './open-question-list.component';
import { getQuestionKey, groupOpenQuestionsByKind } from './open-sbom-questions-by-kind';
import { releaseSbomPageTestActions } from './release-sbom-page-actions.testing';
import { buildOpenQuestion } from './sbom-page.testing';

const { settle } = releaseSbomPageTestActions;

describe('OpenQuestionListComponent, a click with Shift', () => {
  const names = Array.from({ length: 200 }, (_, index) => `wrapper-${String(index).padStart(3, '0')}`);
  const questions = names.flatMap((name) => [
    buildOpenQuestion({ package: `${name}@1` }),
    buildOpenQuestion({ package: `${name}@1`, kind: { type: 'missing_creator' }, field: 'creator' }),
  ]);
  const showList = async () => {
    const fixture = TestBed.createComponent(OpenQuestionListComponent);
    const inputs = { groups: groupOpenQuestionsByKind(questions), nameOf: (id: string) => id, versionOf: () => '', canEdit: true };
    for (const [name, value] of Object.entries(inputs)) fixture.componentRef.setInput(name, value);
    await settle(fixture);
    const click = async (kind: string, position: number, shiftKey = false) => {
      const [first] = names.slice(position);
      fixture.componentInstance.focusRow(getQuestionKey(questions.find((question) => question.package === `${first}@1` && question.kind.type === kind)!));
      await settle(fixture);
      fixture.nativeElement.querySelector(`[data-kind=${kind}] input[aria-label="Select ${first}@1"]`).dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, shiftKey }));
      await settle(fixture);
    };
    const selected = () => questions.filter((question) => fixture.componentInstance.selected().has(getQuestionKey(question))).map((question) => [question.kind.type, names.indexOf(question.package.split('@')[0])]);
    return { click, selected };
  };
  const range = (kind: string, from: number, to: number) => Array.from({ length: to - from + 1 }, (_, index) => [kind, from + index]);

  it('ticks all rows after the last clicked one, also rows that are not rendered', async () => {
    const { click, selected } = await showList();
    await click('missing_license', 3);
    await click('missing_license', 180, true);
    expect(selected()).toEqual(range('missing_license', 3, 180));
  });

  it('works upwards, continues at the last clicked row and removes ticks in the same way', async () => {
    const { click, selected } = await showList();
    await click('missing_license', 9);
    await click('missing_license', 2, true);
    expect(selected()).toEqual(range('missing_license', 2, 9));
    await click('missing_license', 5, true);
    expect(selected()).toEqual(range('missing_license', 6, 9));
    await click('missing_license', 8);
    expect(selected()).toEqual([...range('missing_license', 6, 7), ...range('missing_license', 9, 9)]);
  });

  it('ticks one row when the last clicked row is in another group or does not exist', async () => {
    const { click, selected } = await showList();
    await click('missing_license', 4, true);
    expect(selected()).toEqual(range('missing_license', 4, 4));
    await click('missing_creator', 8, true);
    expect(selected()).toEqual(range('missing_creator', 8, 8));
  });
});

describe('OpenQuestionListComponent, a group with 1001 questions', () => {
  const names = Array.from({ length: 1001 }, (_, index) => `wrapper-${String(index).padStart(4, '0')}`);
  const groups = groupOpenQuestionsByKind(names.map((name) => buildOpenQuestion({ package: `${name}@1` })));

  const showList = async () => {
    const fixture = TestBed.createComponent(OpenQuestionListComponent);
    const inputs = { groups, nameOf: (id: string) => id, versionOf: () => '', canEdit: true };
    for (const [name, value] of Object.entries(inputs)) fixture.componentRef.setInput(name, value);
    await settle(fixture);
    const list = fixture.componentInstance;
    const page = fixture.nativeElement as HTMLElement;
    const selectAll = page.querySelector<HTMLInputElement>('header input')!;
    const button = [...page.querySelectorAll<HTMLButtonElement>('header button')].find((other) => other.textContent?.includes('Answer selected'))!;
    const answerSelected = vi.fn();
    list.answerSelected.subscribe(answerSelected);
    const row = async (position: number) => {
      list.focusRow(getQuestionKey(groups[0].questions[position]));
      await settle(fixture);
      return page.querySelector<HTMLInputElement>(`li input[aria-label="Select ${names[position]}@1"]`)!;
    };
    const click = async (element: HTMLElement) => {
      element.click();
      await settle(fixture);
    };
    return { list, selectAll, button, answerSelected, row, click };
  };

  it('Select all selects every row, also the last one', async () => {
    const { list, selectAll, button, answerSelected, row, click } = await showList();
    await click(selectAll);
    expect(list.selected().size).toBe(1001);
    expect((await row(1000)).checked).toBe(true);
    expect(selectAll.checked).toBe(true);
    expect(button.querySelector('[hidden]')?.textContent).toBe('Select at most 1000 questions');
    await click(button);
    expect(answerSelected).not.toHaveBeenCalled();
  });

  it('one tick less makes the answer possible, the header box is not full', async () => {
    const { list, selectAll, button, answerSelected, row, click } = await showList();
    await click(selectAll);
    await click(await row(3));
    expect(list.selected().size).toBe(1000);
    expect(selectAll.checked).toBe(false);
    expect(selectAll.indeterminate).toBe(true);
    expect(button.querySelector('[hidden]')).toBeNull();
    await click(button);
    expect(answerSelected).toHaveBeenCalledExactlyOnceWith('missing_license');
  });

  it('a tick after 1000 others stays and removes none of them', async () => {
    const { list, selectAll, row, click } = await showList();
    await click(selectAll);
    await click(await row(3));
    await click(await row(3));
    expect(list.selected().size).toBe(1001);
    expect((await row(1000)).checked).toBe(true);
  });
});
