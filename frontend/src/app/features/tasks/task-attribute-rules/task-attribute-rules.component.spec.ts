/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { of, throwError } from 'rxjs';
import { vi } from 'vitest';
import { TaskAttributeRulesComponent } from './task-attribute-rules.component';
import { NotifyService } from '@core/services/notify.service';
import { ProjectsService } from '@core/services/projects.service';
import { TasksService } from '@core/services/tasks.service';
import { AccessState } from '@core/models/access.model';
import { taskAccessData } from '@core/resolvers/access-route.testing';
import type { AttributeRulesResponse, PathRule, TaskDetailsResponse } from '@core/models';

const editor: AccessState = { managed: false, canEdit: true, canTrigger: true };

function pathRule(path: string, extra: Partial<PathRule> = {}): PathRule {
  return {
    path,
    rule: 'decide_from_learned_results',
    count_children_separately: false,
    successful_changes_since_failure: 12,
    successful_builds_before_skip: 30,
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
    retry_passed_count: 0,
    paths,
    ...extra,
  };
}

function setup(
  attributes: AttributeRulesResponse[],
  access: AccessState = editor,
  task: Partial<TaskDetailsResponse> = {},
  service: Partial<TasksService> = {},
) {
  const getAttributeRules = vi.fn(() => of(structuredClone(attributes)));
  const setAttributeRule = vi.fn(() => of('ok'));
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
      { provide: ProjectsService, useValue: { getProject: () => of({ display_name: 'Acme' }) } },
      {
        provide: TasksService,
        useValue: { getTaskInfo: () => of({ display_name: 'Demo Task' }), getAttributeRules, setAttributeRule, ...service },
      },
    ],
  });
  const fixture = TestBed.createComponent(TaskAttributeRulesComponent);
  fixture.detectChanges();
  return { fixture, getAttributeRules, setAttributeRule, notify };
}

const element = (fixture: ComponentFixture<TaskAttributeRulesComponent>) => fixture.nativeElement as HTMLElement;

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

  it('says that nothing was learned yet', () => {
    const { fixture } = setup([]);

    expect(element(fixture).textContent).toContain('No learned attributes');
  });

  it('shows the counted results of an attribute', () => {
    const { fixture } = setup([
      learnedAttribute([pathRule('')], { latest_is_failure: true, skippable_target_failures: 2, retry_passed_count: 1 }),
    ]);
    const text = element(fixture).textContent;

    expect(text).toContain('checks.x86_64-linux.vm');
    expect(text).toContain('Failing');
    expect(text).toContain('2 missed failures');
    expect(text).toContain('1 flaky build');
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

  it('allows rule changes on a task from a configuration file', () => {
    const { fixture } = setup([learnedAttribute([pathRule('docs')])], { ...editor, managed: true });

    expect(fixture.componentInstance.access()).toMatchObject({ managed: false, canEdit: true });
  });
});
