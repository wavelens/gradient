/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { Observable, Subject, of, throwError } from 'rxjs';
import { vi } from 'vitest';
import { TaskAttributeRulesComponent } from './task-attribute-rules.component';
import { NotifyService } from '@core/services/notify.service';
import { ProjectsService } from '@core/services/projects.service';
import { TasksService } from '@core/services/tasks.service';
import { AccessState } from '@core/models/access.model';
import { taskAccessData } from '@core/resolvers/access-route.testing';
import type { AttributeRulesResponse, ConfiguredPathRule, PathRule, TaskDetailsResponse, TaskResponse } from '@core/models';
import { ConfirmService } from '@shared/confirm';

const editor: AccessState = { managed: false, canEdit: true, canTrigger: true };

function pathRule(path: string, extra: Partial<PathRule> = {}): PathRule {
  return {
    path,
    rule: 'decide_from_learned_results',
    count_children_separately: false,
    successful_changes_since_failure: 12,
    successful_builds_before_skip: 30,
    from_task: false,
    skip_build_now: false,
    path_build_break_count: 0,
    ...extra,
  };
}

function learnedAttribute(paths: PathRule[], extra: Partial<AttributeRulesResponse> = {}): AttributeRulesResponse {
  return {
    id: 'a1',
    attribute: 'checks.x86_64-linux.vm',
    branch: 'main',
    latest_is_failure: false,
    skippable_target_failures: 0,
    paths,
    ...extra,
  };
}

function setup(
  attributes: AttributeRulesResponse[],
  access: AccessState = editor,
  task: Partial<TaskDetailsResponse & TaskResponse> = {},
  service: Partial<TasksService> = {},
  confirm: unknown = vi.fn(),
) {
  const getAttributeRules = vi.fn(() => of(structuredClone(attributes)));
  const setAttributeRule = vi.fn(() => of('ok'));
  const updateTask = vi.fn(() => of('ok'));
  const taskInfo = { display_name: 'Demo Task', may_skip_attributes: ['checks.x86_64-linux.*', '!checks.x86_64-linux.docs'], auto_learn_skip_rules: true, skip_path_rules: [], source_repository: null, ...task };
  const notify = { success: vi.fn(), failure: vi.fn() };
  TestBed.configureTestingModule({
    imports: [TaskAttributeRulesComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      {
        provide: ActivatedRoute,
        useValue: {
          snapshot: { paramMap: convertToParamMap({ project: 'acme', task: 'demo' }) },
          data: of({}),
          parent: { data: of(taskAccessData(access, task)) },
        },
      },
      { provide: NotifyService, useValue: notify },
      { provide: ConfirmService, useValue: { confirm } },
      { provide: ProjectsService, useValue: { getProject: () => of({ display_name: 'Acme' }) } },
      {
        provide: TasksService,
        useValue: { getTaskInfo: () => of(taskInfo), getAttributeRules, setAttributeRule, updateTask, ...service },
      },
    ],
  });
  const fixture = TestBed.createComponent(TaskAttributeRulesComponent);
  fixture.detectChanges();
  return { fixture, getAttributeRules, setAttributeRule, updateTask, notify };
}

const element = (fixture: ComponentFixture<TaskAttributeRulesComponent>) => fixture.nativeElement as HTMLElement;

async function settle(fixture: ComponentFixture<TaskAttributeRulesComponent>): Promise<void> {
  for (let round = 0; round < 2; round++) {
    await fixture.whenStable();
    fixture.detectChanges();
  }
}

function openPaths(fixture: ComponentFixture<TaskAttributeRulesComponent>): string[] {
  element(fixture).querySelector<HTMLButtonElement>('.attribute-toggle')!.click();
  fixture.detectChanges();
  return Array.from(element(fixture).querySelectorAll('tbody tr')).map((row) => (row.textContent ?? '').replace(/\s+/g, ' ').trim());
}

describe('TaskAttributeRulesComponent', () => {
  it('shows a visitor outside the project no access and asks the server nothing', () => {
    const { fixture, getAttributeRules } = setup([], { managed: false, canEdit: false, canTrigger: false }, { permissions: [] });

    expect(getAttributeRules).not.toHaveBeenCalled();
    expect(element(fixture).textContent).toContain('Only the members of this project can view this.');
  });

  const patternInputs = (fixture: ComponentFixture<TaskAttributeRulesComponent>) =>
    Array.from(element(fixture).querySelectorAll<HTMLInputElement>('app-wildcard-pattern-editor input'));

  it('saves the attributes pull requests may skip and reloads the learned results', async () => {
    const { fixture, updateTask, getAttributeRules } = setup([]);
    await settle(fixture);
    expect(patternInputs(fixture).map((input) => input.value)).toEqual(['checks.x86_64-linux.*', 'checks.x86_64-linux.docs']);

    patternInputs(fixture)[0].value = 'hydraJobs.vm';
    patternInputs(fixture)[0].dispatchEvent(new Event('input'));
    fixture.detectChanges();
    fixture.componentInstance.saveMaySkipAttributes();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { may_skip_attributes: ['hydraJobs.vm', '!checks.x86_64-linux.docs'], auto_learn_skip_rules: true });
    expect(getAttributeRules).toHaveBeenCalledTimes(2);
  });

  it('stops learning skip rules with a checkbox that is on by default', async () => {
    const { fixture, updateTask, getAttributeRules } = setup([]);
    await settle(fixture);
    const checkbox = element(fixture).querySelector<HTMLInputElement>('#task-auto-learn-skip-rules')!;
    expect(checkbox.checked).toBe(true);

    checkbox.click();
    fixture.detectChanges();
    fixture.componentInstance.saveMaySkipAttributes();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', expect.objectContaining({ auto_learn_skip_rules: false }));
    expect(getAttributeRules).toHaveBeenCalledTimes(2);
  });

  it('loads the patterns and the learned results again after a failure', () => {
    let attempts = 0;
    const patterns = { may_skip_attributes: ['checks.*'], skip_path_rules: [] as ConfiguredPathRule[] } as TaskResponse;
    const { fixture } = setup([learnedAttribute([])], editor, {}, {
      getTaskInfo: () => (attempts++ ? of(patterns) : throwError(() => new Error('offline'))),
    });
    expect(patternInputs(fixture)).toHaveLength(0);

    const retry = Array.from(element(fixture).querySelectorAll('button')).find((button) => button.textContent?.includes('Try Again'))!;
    retry.click();
    fixture.detectChanges();

    expect(patternInputs(fixture)).toHaveLength(1);
    expect(element(fixture).textContent).toContain('checks.x86_64-linux.vm');
  });

  it('locks the patterns during a save and counts a later change as unsaved', async () => {
    const saved = new Subject<string>();
    const { fixture } = setup([], editor, {}, { updateTask: () => saved });
    const component = fixture.componentInstance;
    component.skipForm.patterns = 'hydraJobs.vm';
    component.saveMaySkipAttributes();
    fixture.changeDetectorRef.markForCheck();
    await settle(fixture);
    expect(patternInputs(fixture).every((input) => input.disabled)).toBe(true);

    saved.next('ok');
    await settle(fixture);
    expect(patternInputs(fixture).some((input) => input.disabled)).toBe(false);
    expect(component.unsaved.changed()).toBe(false);
    component.skipForm.patterns = 'hydraJobs.web';
    expect(component.unsaved.changed()).toBe(true);
  });

  it('sends no save without a change', () => {
    const { fixture, updateTask } = setup([]);
    fixture.componentInstance.saveMaySkipAttributes();
    expect(updateTask).not.toHaveBeenCalled();
  });

  it('names the first step while no pattern is saved', () => {
    expect(element(setup([], editor, {}, { getTaskInfo: () => of({ may_skip_attributes: [] as string[], skip_path_rules: [] as ConfiguredPathRule[] } as TaskResponse) }).fixture).textContent).toContain('Save a pattern above first.');
    TestBed.resetTestingModule();
    expect(element(setup([]).fixture).textContent).not.toContain('Save a pattern above first.');
  });

  it('saves an empty list but no broken pattern', () => {
    const { fixture, updateTask } = setup([]);
    fixture.componentInstance.skipForm.patterns = 'checks.#';
    fixture.componentInstance.saveMaySkipAttributes();
    expect(updateTask).not.toHaveBeenCalled();
    fixture.componentInstance.skipForm.patterns = '';
    fixture.componentInstance.saveMaySkipAttributes();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { may_skip_attributes: [], auto_learn_skip_rules: true });
  });

  it('locks the patterns of a task from gradient.toml or the server configuration', async () => {
    for (const [access, task, reason] of [
      [editor, { source_repository: 'r1' }, '[aria-label="Set in gradient.toml"]'],
      [{ ...editor, managed: true }, {}, 'app-server-configuration-managed-lock-button'],
    ] as const) {
      const { fixture, updateTask } = setup([learnedAttribute([])], access, task);
      await settle(fixture);
      expect(patternInputs(fixture).every((input) => input.disabled)).toBe(true);
      expect(element(fixture).querySelector<HTMLInputElement>('#task-auto-learn-skip-rules')!.disabled).toBe(true);
      expect(element(fixture).querySelector(`gr-form-field ${reason}`)).not.toBeNull();
      expect(element(fixture).textContent).not.toContain('Save Changes');
      expect(element(fixture).textContent).toContain('New Path Rule');
      fixture.componentInstance.saveMaySkipAttributes();
      expect(updateTask).not.toHaveBeenCalled();
      TestBed.resetTestingModule();
    }
  });

  it('says that nothing was learned yet', () => {
    const { fixture } = setup([]);

    expect(element(fixture).textContent).toContain('No learned attributes');
  });

  it('shows the counted results of an attribute', () => {
    const { fixture } = setup([
      learnedAttribute([pathRule('')], { latest_is_failure: true, skippable_target_failures: 2 }),
    ]);
    const text = element(fixture).textContent;

    expect(text).toContain('checks.x86_64-linux.vm');
    expect(text).toContain('Failing');
    expect(text).toContain('2 missed failures');
    expect(text).not.toContain('flaky');
    expect(text).not.toContain('1 path');
  });

  it('shows the branch only if attributes were learned on more than one', () => {
    const one = learnedAttribute([]);
    const { fixture } = setup([one, { ...one, id: 'a2', branch: 'release' }]);
    expect(element(fixture).textContent).toContain('release');

    TestBed.resetTestingModule();
    expect(element(setup([{ ...one, branch: 'release' }]).fixture).textContent).not.toContain('release');
  });

  it('lists how close each path is to a skip after a click on the attribute', () => {
    const { fixture } = setup([
      learnedAttribute([
        pathRule('backend'),
        pathRule('docs', { successful_changes_since_failure: 30, skip_build_now: true }),
        pathRule('nixos', { count_children_separately: true, successful_changes_since_failure: 40 }),
        pathRule('flake.lock', { successful_builds_before_skip: null, successful_changes_since_failure: 99 }),
      ]),
    ]);
    expect(element(fixture).querySelector('tbody')).toBeNull();

    const rows = openPaths(fixture);

    expect(rows[0]).toContain('12 of 30');
    expect(rows[2]).toContain('Counted per subpath');
    expect(rows[3]).toContain('Always builds');
    expect(rows.map((row) => row.includes('Can skip'))).toEqual([false, true, false, false]);
  });

  it('saves a changed rule and loads the list again', () => {
    const { fixture, getAttributeRules, setAttributeRule } = setup([learnedAttribute([pathRule('docs')])]);
    const component = fixture.componentInstance;

    component.savePathRule(component.attributes()[0], 'docs', 'ignore_path_changes');

    expect(setAttributeRule).toHaveBeenCalledWith('acme', 'demo', {
      attribute_build_learning: 'a1',
      path: 'docs',
      rule: 'ignore_path_changes',
    });
    expect(getAttributeRules).toHaveBeenCalledTimes(2);
  });

  it('brings the saved rule back after a failed save', () => {
    const { fixture, notify } = setup([learnedAttribute([pathRule('docs')])], editor, {}, {
      setAttributeRule: () => throwError(() => new Error('offline')),
    });
    const component = fixture.componentInstance;
    component.attributes()[0].paths[0].rule = 'ignore_path_changes';

    component.savePathRule(component.attributes()[0], 'docs', 'ignore_path_changes');

    expect(notify.failure).toHaveBeenCalled();
    expect(component.attributes()[0].paths[0].rule).toBe('decide_from_learned_results');
  });

  it('refuses a new rule for a path outside the repository', () => {
    const { fixture, setAttributeRule } = setup([learnedAttribute([])]);
    const component = fixture.componentInstance;
    component.openNewRuleDialog(component.attributes()[0]);

    for (const path of ['', ' ', '/etc', '../other', 'a//b', './a']) {
      component.newRule.path = path;
      component.saveNewRule();
    }
    expect(setAttributeRule).not.toHaveBeenCalled();

    component.newRule.path = 'nixos/modules/';
    component.saveNewRule();
    expect(setAttributeRule).toHaveBeenCalledOnce();
    expect(component.newRuleAttribute()).toBeNull();
  });

  it('keeps the dialog open with the error of a failed new rule', () => {
    const { fixture } = setup([learnedAttribute([])], editor, {}, { setAttributeRule: () => throwError(() => new Error('offline')) });
    const component = fixture.componentInstance;
    component.openNewRuleDialog(component.attributes()[0]);
    component.newRule.path = 'docs';

    component.saveNewRule();

    expect(component.dialogError()).not.toBeNull();
    expect(component.newRuleAttribute()).not.toBeNull();
  });

  it('gives a viewer no way to change a rule', () => {
    const { fixture } = setup([learnedAttribute([pathRule('docs')])], { managed: false, canEdit: false, canTrigger: false });
    openPaths(fixture);

    expect(element(fixture).textContent).not.toContain('New Path Rule');
    expect(fixture.componentInstance.access().canEdit).toBe(false);
  });

  it('locks only the paths with a rule of the task itself', async () => {
    const fromTask = pathRule('web', { rule: 'ignore_path_changes', from_task: true });
    const { fixture } = setup([learnedAttribute([pathRule('docs'), fromTask])]);

    openPaths(fixture);
    await settle(fixture);

    const rows = Array.from(element(fixture).querySelectorAll('tbody tr'));
    expect(rows.map((row) => row.querySelector<HTMLButtonElement>('gr-select button, gr-select select')!.disabled)).toEqual([false, true]);
    expect(rows.map((row) => !!row.querySelector('gr-icon[name="lock"]'))).toEqual([false, true]);
  });

  const taskPathRules: ConfiguredPathRule[] = [
    { attributes: [], path: 'docs', rule: 'ignore_path_changes' },
    { attributes: ['checks.*.vm', 'checks.*.e2e'], path: 'nixos/modules', rule: 'always_build_attribute_on_path_change' },
  ];
  const taskPathRuleRows = (fixture: ComponentFixture<TaskAttributeRulesComponent>) =>
    Array.from(element(fixture).querySelectorAll('gr-settings-section tbody tr'));

  it('changes and deletes the path rules of a task', async () => {
    const confirm = vi.fn(({ action }: { action: () => Observable<unknown> }) => action());
    const { fixture, updateTask } = setup([], editor, { skip_path_rules: taskPathRules }, {}, confirm);
    await settle(fixture);
    expect(taskPathRuleRows(fixture).map((row) => Array.from(row.querySelectorAll('.path-name')).map((cell) => cell.textContent))).toEqual([
      ['docs', 'All'],
      ['nixos/modules', 'checks.*.vm, checks.*.e2e'],
    ]);

    fixture.componentInstance.savePathRules(fixture.componentInstance.pathRules()[0], 'decide_from_learned_results');
    const changed = { ...taskPathRules[0], rule: 'decide_from_learned_results' };
    expect(updateTask).toHaveBeenLastCalledWith('acme', 'demo', { skip_path_rules: [changed, taskPathRules[1]] });
    fixture.detectChanges();

    taskPathRuleRows(fixture)[1].querySelector<HTMLButtonElement>('button[icon="delete"]')!.click();
    expect(updateTask).toHaveBeenLastCalledWith('acme', 'demo', { skip_path_rules: [changed] });
    fixture.detectChanges();
    expect(taskPathRuleRows(fixture)).toHaveLength(1);
  });

  it('shows the path rules of a task from a file read-only', async () => {
    const { fixture } = setup([], { ...editor, managed: true }, { skip_path_rules: taskPathRules });
    await settle(fixture);

    const [row] = taskPathRuleRows(fixture);
    expect(row.querySelector<HTMLButtonElement>('gr-select button, gr-select select')!.disabled).toBe(true);
    expect(row.querySelector('button[icon="delete"]')).toBeNull();
  });

  it('allows rule changes on a task from a configuration file', () => {
    const { fixture } = setup([learnedAttribute([pathRule('docs')])], { ...editor, managed: true });

    expect(fixture.componentInstance.access()).toMatchObject({ managed: false, canEdit: true });
  });
});
