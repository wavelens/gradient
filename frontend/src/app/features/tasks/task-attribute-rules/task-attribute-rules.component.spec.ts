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

type LearnedAttribute = AttributeRulesResponse & { paths: PathRule[] };

function learnedAttribute(paths: PathRule[], extra: Partial<AttributeRulesResponse> = {}): LearnedAttribute {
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
  attributes: LearnedAttribute[],
  access: AccessState = editor,
  task: Partial<TaskDetailsResponse & TaskResponse> = {},
  service: Partial<TasksService> = {},
  confirm: unknown = vi.fn(),
) {
  const getAttributeRules = vi.fn(() => of(attributes.map(({ paths: _, ...attribute }) => attribute)));
  const getAttributeRule = vi.fn((_project: string, _task: string, id: string) =>
    of(structuredClone(attributes.find((attribute) => attribute.id === id)!.paths)));
  const setAttributeRule = vi.fn(() => of('ok'));
  const taskInfo = { display_name: 'Demo Task', auto_learn_wildcards: ['checks.x86_64-linux.*', '!checks.x86_64-linux.docs'], skip_path_rules: [], source_repository: null, ...task };
  const getTaskInfo = vi.fn((): Observable<unknown> => of({ ...taskInfo }));
  const updateTask = vi.fn((_project: string, _task: string, changed: object) => {
    Object.assign(taskInfo, changed);
    return of('ok');
  });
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
        useValue: { getTaskInfo, getAttributeRules, getAttributeRule, setAttributeRule, updateTask, ...service },
      },
    ],
  });
  const fixture = TestBed.createComponent(TaskAttributeRulesComponent);
  fixture.detectChanges();
  return { fixture, getAttributeRules, getAttributeRule, setAttributeRule, getTaskInfo, updateTask, taskInfo, notify };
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

  it('saves the auto-learn wildcards and reloads the learned results', async () => {
    const { fixture, updateTask, getAttributeRules } = setup([]);
    await settle(fixture);
    expect(patternInputs(fixture).map((input) => input.value)).toEqual(['checks.x86_64-linux.*', 'checks.x86_64-linux.docs']);

    patternInputs(fixture)[0].value = 'hydraJobs.vm';
    patternInputs(fixture)[0].dispatchEvent(new Event('input'));
    fixture.detectChanges();
    fixture.componentInstance.saveAutoLearnWildcards();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { auto_learn_wildcards: ['hydraJobs.vm', '!checks.x86_64-linux.docs'] });
    expect(getAttributeRules).toHaveBeenCalledTimes(2);
  });

  it('loads the patterns and the learned results again after a failure', () => {
    let attempts = 0;
    const patterns = { auto_learn_wildcards: ['checks.*'], skip_path_rules: [] as ConfiguredPathRule[] } as TaskResponse;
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
    component.saveAutoLearnWildcards();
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
    fixture.componentInstance.saveAutoLearnWildcards();
    expect(updateTask).not.toHaveBeenCalled();
  });

  it('names the first step while no pattern is saved', () => {
    expect(element(setup([], editor, {}, { getTaskInfo: () => of({ auto_learn_wildcards: [] as string[], skip_path_rules: [] as ConfiguredPathRule[] } as TaskResponse) }).fixture).textContent).toContain('Save Auto-Learn Wildcards above or add a new wildcard.');
    TestBed.resetTestingModule();
    expect(element(setup([]).fixture).textContent).not.toContain('Save Auto-Learn Wildcards above or add a new wildcard.');
  });

  it('saves an empty list but no broken pattern', () => {
    const { fixture, updateTask } = setup([]);
    fixture.componentInstance.skipForm.patterns = 'checks.#';
    fixture.componentInstance.saveAutoLearnWildcards();
    expect(updateTask).not.toHaveBeenCalled();
    fixture.componentInstance.skipForm.patterns = '';
    fixture.componentInstance.saveAutoLearnWildcards();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { auto_learn_wildcards: [] });
  });

  it('locks the patterns of a task from gradient.toml or the server configuration', async () => {
    for (const [access, task, reason] of [
      [editor, { source_repository: 'r1' }, '[aria-label="Set in gradient.toml"]'],
      [{ ...editor, managed: true }, {}, 'app-server-configuration-managed-lock-button'],
    ] as const) {
      const { fixture, updateTask } = setup([learnedAttribute([])], access, task);
      await settle(fixture);
      expect(patternInputs(fixture).every((input) => input.disabled)).toBe(true);
      expect(element(fixture).querySelector(`gr-form-field ${reason}`)).not.toBeNull();
      expect(element(fixture).textContent).not.toContain('Save Changes');
      expect(element(fixture).textContent).toContain('New Path Rule');
      expect(element(fixture).textContent).not.toContain('New Wildcard');
      fixture.componentInstance.saveAutoLearnWildcards();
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

  it('loads the paths of an attribute only once it is opened', () => {
    const { fixture, getAttributeRule } = setup([learnedAttribute([pathRule('docs')]), learnedAttribute([], { id: 'a2' })]);
    expect(getAttributeRule).not.toHaveBeenCalled();

    openPaths(fixture);

    expect(getAttributeRule.mock.calls).toEqual([['acme', 'demo', 'a1']]);
  });

  it('offers another try after the paths of an attribute failed to load', () => {
    let attempts = 0;
    const { fixture } = setup([learnedAttribute([])], editor, {}, {
      getAttributeRule: () => (attempts++ ? of([pathRule('docs')]) : throwError(() => new Error('offline'))),
    });
    expect(openPaths(fixture)).toEqual([]);

    Array.from(element(fixture).querySelectorAll('button')).find((button) => button.textContent?.includes('Try Again'))!.click();
    fixture.detectChanges();

    expect(element(fixture).querySelector('tbody tr')?.textContent).toContain('docs');
  });

  it('saves a changed rule and loads the paths again', () => {
    const { fixture, getAttributeRule, setAttributeRule } = setup([learnedAttribute([pathRule('docs')])]);
    const component = fixture.componentInstance;
    openPaths(fixture);

    component.changePathRule(component.attributes()[0], component.rulesOrErrorByAttributeId().get('a1')!.rules![0], 'ignore_path_changes');

    expect(setAttributeRule).toHaveBeenCalledWith('acme', 'demo', {
      attribute_build_learning: 'a1',
      path: 'docs',
      rule: 'ignore_path_changes',
    });
    expect(getAttributeRule).toHaveBeenCalledTimes(2);
  });

  it('brings the saved rule back after a failed save', () => {
    const { fixture, notify } = setup([learnedAttribute([pathRule('docs')])], editor, {}, {
      setAttributeRule: () => throwError(() => new Error('offline')),
    });
    const component = fixture.componentInstance;
    openPaths(fixture);

    const path = () => component.rulesOrErrorByAttributeId().get('a1')!.rules![0];
    component.changePathRule(component.attributes()[0], path(), 'ignore_path_changes');

    expect(notify.failure).toHaveBeenCalled();
    expect(path().rule).toBe('decide_from_learned_results');
  });

  const names = (fixture: ComponentFixture<TaskAttributeRulesComponent>) =>
    Array.from(element(fixture).querySelectorAll('.attribute-name')).map((name) => name.textContent);
  const twoHundredAttributes = () =>
    Array.from({ length: 200 }, (_, index) =>
      learnedAttribute([], { id: `a${index}`, attribute: `checks.x86_64-linux.vm-${index}`, latest_is_failure: index === 150 }),
    );
  const search = (fixture: ComponentFixture<TaskAttributeRulesComponent>, text: string) => {
    const field = element(fixture).querySelector<HTMLInputElement>('input[type="search"]')!;
    field.value = text;
    field.dispatchEvent(new Event('input'));
    fixture.detectChanges();
  };

  it('shows 200 attributes page by page with failing attributes first', () => {
    const { fixture } = setup(twoHundredAttributes());
    expect(names(fixture)).toHaveLength(25);
    expect(names(fixture).slice(0, 2)).toEqual(['checks.x86_64-linux.vm-150', 'checks.x86_64-linux.vm-0']);
    expect(element(fixture).textContent).toContain('Showing 25 of 200');

    element(fixture).querySelector<HTMLButtonElement>('gr-load-more button')!.click();
    fixture.detectChanges();
    expect(names(fixture)).toHaveLength(50);
  });

  it('finds one of 200 attributes and a wildcard by a part of the name', () => {
    const { fixture } = setup(twoHundredAttributes(), editor, { skip_path_rules: wildcardRules });
    search(fixture, 'VM-19');
    expect(names(fixture)).toHaveLength(11);
    search(fixture, 'e2e');
    expect(names(fixture)).toEqual(['checks.*.vm, checks.*.e2e']);
    search(fixture, 'nothing');
    expect(element(fixture).textContent).toContain('No matching attributes');
    search(fixture, '');
    expect(names(fixture)).toHaveLength(25);
  });

  it('shows no search for a list that fits on one page', () => {
    const { fixture } = setup(twoHundredAttributes().slice(0, 25));
    expect(element(fixture).querySelector('input[type="search"]')).toBeNull();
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
    expect(component.newPathRuleTarget()).toBeNull();
  });

  it('keeps the dialog open with the error of a failed new rule', () => {
    const { fixture } = setup([learnedAttribute([])], editor, {}, { setAttributeRule: () => throwError(() => new Error('offline')) });
    const component = fixture.componentInstance;
    component.openNewRuleDialog(component.attributes()[0]);
    component.newRule.path = 'docs';

    component.saveNewRule();

    expect(component.dialogError()).not.toBeNull();
    expect(component.newPathRuleTarget()).not.toBeNull();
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

    const pathRows = Array.from(element(fixture).querySelectorAll('tbody tr'));
    expect(pathRows.map((row) => row.querySelector<HTMLButtonElement>('gr-select button, gr-select select')!.disabled)).toEqual([false, true]);
    expect(pathRows.map((row) => !!row.querySelector('gr-icon[name="lock"]'))).toEqual([false, true]);
  });

  const wildcardRules: ConfiguredPathRule[] = [
    { attributes: ['checks.**'], path: 'docs', rule: 'ignore_path_changes' },
    { attributes: ['checks.*.vm', 'checks.*.e2e'], path: 'nixos/modules', rule: 'always_build_attribute_on_path_change' },
    { attributes: ['checks.**'], path: 'web', rule: 'ignore_path_changes' },
  ];
  const openWildcard = async (fixture: ComponentFixture<TaskAttributeRulesComponent>, index = 0) => {
    element(fixture).querySelectorAll<HTMLButtonElement>('.attribute-toggle')[index].click();
    fixture.detectChanges();
    await settle(fixture);
  };
  const rows = (fixture: ComponentFixture<TaskAttributeRulesComponent>) => Array.from(element(fixture).querySelectorAll('tbody tr'));

  it('lists each wildcard once with its own paths above the learned attributes', async () => {
    const { fixture } = setup([learnedAttribute([])], editor, { skip_path_rules: wildcardRules });
    expect(names(fixture)).toEqual(['checks.**', 'checks.*.vm, checks.*.e2e', 'checks.x86_64-linux.vm']);
    expect(element(fixture).textContent).toContain('2 path rules');

    await openWildcard(fixture);
    expect(rows(fixture).map((row) => row.querySelector('.path-name')!.textContent?.trim())).toEqual(['docs', 'web']);
  });

  it('changes and deletes the rules of a wildcard', async () => {
    const confirm = vi.fn(({ action }: { action: () => Observable<unknown> }) => action());
    const { fixture, updateTask } = setup([], editor, { skip_path_rules: wildcardRules }, {}, confirm);
    await openWildcard(fixture);

    fixture.componentInstance.savePathRules(fixture.componentInstance.pathRules()[0], 'decide_from_learned_results');
    const changed = { ...wildcardRules[0], rule: 'decide_from_learned_results' };
    expect(updateTask).toHaveBeenLastCalledWith('acme', 'demo', { skip_path_rules: [changed, wildcardRules[1], wildcardRules[2]] });
    fixture.detectChanges();

    for (const left of [[wildcardRules[1], wildcardRules[2]], [wildcardRules[1]]]) {
      rows(fixture)[0].querySelector<HTMLButtonElement>('button[icon="delete"]')!.click();
      expect(updateTask).toHaveBeenLastCalledWith('acme', 'demo', { skip_path_rules: left });
      fixture.detectChanges();
    }
    expect(names(fixture)).toEqual(['checks.*.vm, checks.*.e2e']);
  });

  it('adds a wildcard with its first path rule', () => {
    const { fixture, updateTask } = setup([], editor, { skip_path_rules: wildcardRules.slice(0, 1) });
    const component = fixture.componentInstance;
    Array.from(element(fixture).querySelectorAll('button')).find((button) => button.textContent?.includes('New Wildcard'))!.click();
    expect(component.newRule.rule).toBe('ignore_path_changes');
    component.newRule.path = 'docs/';

    for (const wildcard of ['', 'checks.#', '!checks.vm']) {
      component.newRule.attributes = wildcard;
      component.saveNewRule();
    }
    expect(updateTask).not.toHaveBeenCalled();

    component.newRule.attributes = 'packages.*,!packages.app';
    component.saveNewRule();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', {
      skip_path_rules: [wildcardRules[0], { attributes: ['packages.*', '!packages.app'], path: 'docs', rule: 'ignore_path_changes' }],
    });
    expect(component.newPathRuleTarget()).toBeNull();
    fixture.detectChanges();
    expect(names(fixture)).toEqual(['checks.**', 'packages.*, !packages.app']);
  });

  it('adds a path to a wildcard behind its other paths and replaces the rule of a known path', () => {
    const { fixture, updateTask } = setup([], editor, { skip_path_rules: wildcardRules.slice(0, 2) });
    const component = fixture.componentInstance;
    const add = (path: string, rule: ConfiguredPathRule['rule']) => {
      component.openNewRuleDialog(component.matchingPathRulesByWildcard()[0]);
      component.newRule.path = path;
      component.newRule.rule = rule;
      component.saveNewRule();
    };

    add('web', 'ignore_path_changes');
    expect(updateTask).toHaveBeenLastCalledWith('acme', 'demo', { skip_path_rules: [wildcardRules[0], wildcardRules[2], wildcardRules[1]] });
    add('docs', 'always_build_attribute_on_path_change');
    expect(updateTask).toHaveBeenLastCalledWith('acme', 'demo', {
      skip_path_rules: [{ ...wildcardRules[0], rule: 'always_build_attribute_on_path_change' }, wildcardRules[2], wildcardRules[1]],
    });
  });

  it('keeps path rules that were added elsewhere since the page was opened', async () => {
    const confirm = vi.fn(({ action }: { action: () => Observable<unknown> }) => action());
    const { fixture, updateTask, getTaskInfo, taskInfo } = setup([], editor, { skip_path_rules: wildcardRules.slice(0, 1) }, {}, confirm);
    const component = fixture.componentInstance;
    const addedElsewhere = (...rules: ConfiguredPathRule[]) => getTaskInfo.mockReturnValue(of({ ...taskInfo, skip_path_rules: rules }));
    const always: ConfiguredPathRule = { ...wildcardRules[0], rule: 'always_build_attribute_on_path_change' };

    addedElsewhere(...wildcardRules);
    component.savePathRules(component.pathRules()[0], always.rule);
    expect(updateTask).toHaveBeenLastCalledWith('acme', 'demo', { skip_path_rules: [always, wildcardRules[1], wildcardRules[2]] });
    expect(component.pathRules()).toEqual([always, wildcardRules[1], wildcardRules[2]]);

    const app: ConfiguredPathRule = { attributes: ['packages.app'], path: 'app', rule: 'ignore_path_changes' };
    addedElsewhere(always, wildcardRules[1], wildcardRules[2], app);
    component.deletePathRule(component.pathRules()[1]);
    expect(updateTask).toHaveBeenLastCalledWith('acme', 'demo', { skip_path_rules: [always, wildcardRules[2], app] });

    addedElsewhere(always);
    component.openNewRuleDialog();
    component.newRule = { attributes: 'packages.cli', path: 'cli', rule: 'ignore_path_changes' };
    component.saveNewRule();
    expect(updateTask).toHaveBeenLastCalledWith('acme', 'demo', {
      skip_path_rules: [always, { attributes: ['packages.cli'], path: 'cli', rule: 'ignore_path_changes' }],
    });
  });

  it('does not add a rule again that was deleted elsewhere since the page was opened', () => {
    const { fixture, updateTask, getTaskInfo, taskInfo, notify } = setup([], editor, { skip_path_rules: wildcardRules });
    const component = fixture.componentInstance;
    getTaskInfo.mockReturnValue(of({ ...taskInfo, skip_path_rules: wildcardRules.slice(1) }));

    component.savePathRules(component.pathRules()[0], 'always_build_attribute_on_path_change');

    expect(updateTask).not.toHaveBeenCalled();
    expect(component.pathRules()).toEqual(wildcardRules.slice(1));
    expect(notify.failure).toHaveBeenCalled();
    expect(notify.success).not.toHaveBeenCalled();
    expect(component.saving()).toBe(false);
  });

  it('keeps wildcards that were added or deleted elsewhere since the page was opened', () => {
    const { fixture, updateTask, getTaskInfo, taskInfo } = setup([], editor, { auto_learn_wildcards: ['checks.a', 'checks.b', 'checks.c'] });
    const component = fixture.componentInstance;
    getTaskInfo.mockReturnValue(of({ ...taskInfo, auto_learn_wildcards: ['checks.a', 'checks.c', 'checks.added'] }));

    component.skipForm.patterns = 'checks.b,checks.c,checks.new';
    component.saveAutoLearnWildcards();

    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { auto_learn_wildcards: ['checks.c', 'checks.new', 'checks.added'] });
    expect(component.skipForm.patterns).toBe('checks.c,checks.new,checks.added');
    expect(component.unsaved.changed()).toBe(false);
  });

  it('saves nothing when the current task does not load', () => {
    const { fixture, updateTask, getTaskInfo, notify } = setup([], editor, { skip_path_rules: wildcardRules });
    getTaskInfo.mockReturnValue(throwError(() => new Error('offline')));

    fixture.componentInstance.savePathRules(fixture.componentInstance.pathRules()[0], 'decide_from_learned_results');

    expect(updateTask).not.toHaveBeenCalled();
    expect(notify.failure).toHaveBeenCalled();
    expect(fixture.componentInstance.saving()).toBe(false);
  });

  it('shows the rules of a wildcard from a file read-only', async () => {
    const { fixture } = setup([], { ...editor, managed: true }, { skip_path_rules: wildcardRules });
    await openWildcard(fixture);

    const [row] = rows(fixture);
    expect(row.querySelector<HTMLButtonElement>('gr-select button, gr-select select')!.disabled).toBe(true);
    expect(row.querySelector('button[icon="delete"]')).toBeNull();
    expect(element(fixture).textContent).not.toContain('New Path Rule');
  });

  it('allows rule changes on a task from a configuration file', () => {
    const { fixture } = setup([learnedAttribute([pathRule('docs')])], { ...editor, managed: true });

    expect(fixture.componentInstance.access()).toMatchObject({ managed: false, canEdit: true });
  });
});
