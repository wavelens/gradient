/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { Router, provideRouter } from '@angular/router';
import { of, throwError } from 'rxjs';
import { ProjectsService } from '@core/services/projects.service';
import { TasksService } from '@core/services/tasks.service';
import { NotifyService } from '@core/services/notify.service';
import { ApiError } from '@core/services/api.service';
import { AddRepositoryComponent } from './add-repository.component';

async function setup({ projectName = null, autoFocusUrlInput = false }: { projectName?: string | null; autoFocusUrlInput?: boolean } = {}) {
  const projects = { createProject: vi.fn(() => of({ id: 'id', name: 'app', url: '', repository_task_name: 'app' as string | undefined })) };
  const tasks = {
    createTask: vi.fn(() => of({ id: 'id', name: 'app', url: '' })),
    startEvaluation: vi.fn(() => of({ id: 'eval', name: 'eval', url: '' })),
  };
  const notify = { failure: vi.fn() };
  TestBed.configureTestingModule({
    imports: [AddRepositoryComponent],
    providers: [
      provideRouter([]),
      { provide: ProjectsService, useValue: projects },
      { provide: TasksService, useValue: tasks },
      { provide: NotifyService, useValue: notify },
    ],
  });
  const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
  const fixture = TestBed.createComponent(AddRepositoryComponent);
  fixture.componentRef.setInput('projectName', projectName);
  fixture.componentRef.setInput('autoFocusUrlInput', autoFocusUrlInput);
  const root = fixture.nativeElement as HTMLElement;
  document.body.appendChild(root);
  fixture.autoDetectChanges();
  await fixture.whenStable();
  const input = () => root.querySelector<HTMLInputElement>('#add-repository-url')!;
  const type = async (value: string) => {
    input().value = value;
    input().dispatchEvent(new Event('input'));
    await fixture.whenStable();
  };
  const pressEnter = async () => {
    root.querySelector('form')!.dispatchEvent(new Event('submit'));
    await fixture.whenStable();
  };
  const error = () => root.querySelector('.field-error')?.textContent?.trim() ?? null;
  return { root, projects, tasks, notify, navigate, input, type, pressEnter, error, fixture };
}

describe('AddRepositoryComponent', () => {
  it('creates a project from the URL alone and opens the task the server named', async () => {
    const { projects, navigate, type, pressEnter } = await setup();
    projects.createProject.mockReturnValueOnce(of({ id: 'id', name: 'app-2', url: '', repository_task_name: 'app-3' }));
    await type('  https://github.com/acme/app  ');
    await pressEnter();
    expect(projects.createProject).toHaveBeenCalledWith({ repository_url: 'https://github.com/acme/app' });
    expect(navigate.mock.calls[0][0].toString()).toBe('/project/app-2/task/app-3');
  });

  it('explains an empty or malformed URL under the input without a request', async () => {
    const { projects, type, pressEnter, error } = await setup();
    await pressEnter();
    expect(error()).toBe('Enter the repository URL.');
    await type('not a url');
    expect(error()).toBeNull();
    await pressEnter();
    expect(error()).toContain('Invalid repository URL');
    expect(projects.createProject).not.toHaveBeenCalled();
  });

  it('shows the server refusal under the input and lets the user try again', async () => {
    const { projects, navigate, type, pressEnter, error, root } = await setup();
    projects.createProject.mockReturnValueOnce(throwError(() => new ApiError('You cannot create projects.', 403)));
    await type('https://github.com/acme/app');
    await pressEnter();
    expect(error()).toBe('You cannot create projects.');
    expect(navigate).not.toHaveBeenCalled();
    expect(root.querySelector<HTMLButtonElement>('button[type="submit"]')!.disabled).toBe(false);
  });

  it('lets the server name the task of an existing project, starts its first evaluation and opens it', async () => {
    const { tasks, projects, navigate, type, pressEnter } = await setup({ projectName: 'acme' });
    await type('git@github.com:acme/Web-App.git');
    await pressEnter();
    expect(projects.createProject).not.toHaveBeenCalled();
    expect(tasks.createTask).toHaveBeenCalledWith('acme', {
      description: '',
      repository: 'git@github.com:acme/Web-App.git',
      wildcard: 'packages.x86_64-linux.**,checks.x86_64-linux.*',
    });
    expect(tasks.startEvaluation).toHaveBeenCalledWith('acme', 'app');
    expect(navigate.mock.calls[0][0].toString()).toBe('/project/acme/task/app');
  });

  it('still opens the new task when its first evaluation fails to start', async () => {
    const { tasks, notify, navigate, type, pressEnter } = await setup({ projectName: 'acme' });
    tasks.startEvaluation.mockReturnValueOnce(throwError(() => new ApiError('No worker', 409)));
    await type('https://github.com/acme/app');
    await pressEnter();
    expect(notify.failure).toHaveBeenCalled();
    expect(navigate.mock.calls[0][0].toString()).toBe('/project/acme/task/app');
  });

  it('carries the typed URL to all task options of an existing project', async () => {
    const { root, type } = await setup({ projectName: 'acme' });
    await type('https://github.com/acme/app');
    const link = root.querySelector('[data-testid="add-repository-more-options"]');
    expect(link?.getAttribute('href')).toBe('/project/acme/connect?repository=https:%2F%2Fgithub.com%2Facme%2Fapp');
  });

  it('offers no task options without a project', async () => {
    expect((await setup()).root.querySelector('[data-testid="add-repository-more-options"]')).toBeNull();
  });

  it('focuses the URL input when it is the main action of the page', async () => {
    const { input } = await setup({ autoFocusUrlInput: true });
    expect(document.activeElement).toBe(input());
  });

  it('leaves the focus alone when it is not the main action of the page', async () => {
    const { input } = await setup();
    expect(document.activeElement).not.toBe(input());
  });
});
