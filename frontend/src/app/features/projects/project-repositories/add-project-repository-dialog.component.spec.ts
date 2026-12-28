/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { Observable, Subject, of, throwError } from 'rxjs';
import { vi } from 'vitest';
import { GitHostConnectionSummary, ProjectTaskRepositorySummary } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { GitHostConnectionsApi } from '@core/services/git-host-connections.service';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { AddProjectRepositoryDialogComponent } from './add-project-repository-dialog.component';
import { buttonIn, chooseOption, connection, settled, web } from './project-repository.testing';

async function openDialog(connections: Observable<GitHostConnectionSummary[]> = of([connection('c1', 'Acme GitHub')])) {
  const list = vi.fn((_owner: unknown, _repository?: string) => connections);
  const add = vi.fn((): Observable<ProjectTaskRepositorySummary> => of(web));
  TestBed.configureTestingModule({
    imports: [AddProjectRepositoryDialogComponent],
    providers: [
      provideRouter([]),
      { provide: ProjectGitRepositoryService, useValue: { add } },
      { provide: GitHostConnectionsApi, useValue: { list } },
    ],
  });
  const fixture = TestBed.createComponent(AddProjectRepositoryDialogComponent);
  fixture.componentRef.setInput('projectUrlName', 'acme');
  fixture.componentRef.setInput('visible', true);
  const added = vi.fn();
  fixture.componentInstance.repositoryAdded.subscribe(added);
  await settled(fixture);
  const dialog = () => document.querySelector<HTMLElement>('[role="dialog"]');
  const enterUrl = async (url: string) => {
    const field = dialog()!.querySelector<HTMLInputElement>('#project-repository-url')!;
    field.value = url;
    field.dispatchEvent(new Event('input'));
    await settled(fixture);
    return field;
  };
  const enterUrlAndPause = async (url: string) => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    const field = dialog()!.querySelector<HTMLInputElement>('#project-repository-url')!;
    field.value = url;
    field.dispatchEvent(new Event('input'));
    fixture.detectChanges();
    vi.advanceTimersByTime(400);
    vi.useRealTimers();
    await settled(fixture);
  };
  const submit = async (url: string) => {
    await enterUrl(url);
    buttonIn(dialog()!, 'Add')!.click();
    await settled(fixture);
  };
  return { fixture, add, added, dialog, enterUrl, enterUrlAndPause, list, submit };
}

describe('AddProjectRepositoryDialogComponent', () => {
  it('adds the trimmed URL and lets the server choose the connection', async () => {
    const { fixture, add, added, submit } = await openDialog();
    await submit(` ${web.repository} `);
    expect(add).toHaveBeenCalledWith('acme', web.repository, null);
    expect(added).toHaveBeenCalledWith(web);
    expect(fixture.componentInstance.visible()).toBe(false);
  });

  it('sends the chosen connection', async () => {
    const { fixture, add, submit } = await openDialog();
    await chooseOption(fixture, 'project-repository-add-connection', 'Acme GitHub');
    await submit(web.repository);
    expect(add).toHaveBeenCalledWith('acme', web.repository, 'c1');
  });

  it('can add a repository although the connections failed to load', async () => {
    const { add, dialog, submit } = await openDialog(throwError(() => new ApiError('Connections are not available.', 500)));
    expect(dialog()!.textContent).toContain('Connections are not available.');
    await submit(web.repository);
    expect(add).toHaveBeenCalledWith('acme', web.repository, null);
  });

  it('sends one request for two clicks', async () => {
    const { add, dialog, submit } = await openDialog();
    add.mockReturnValue(new Subject());
    await submit(web.repository);
    buttonIn(dialog()!, 'Add')!.click();
    expect(add).toHaveBeenCalledTimes(1);
  });

  it('stays open with the reason when the server refuses the repository', async () => {
    const { add, added, dialog, submit } = await openDialog();
    add.mockReturnValue(throwError(() => new ApiError('This repository is already in the project.', 409)));
    await submit(web.repository);
    expect(dialog()!.textContent).toContain('This repository is already in the project.');
    expect(added).not.toHaveBeenCalled();
  });

  it('marks the URL field for a repository that is already in the list', async () => {
    const { fixture, add, dialog, submit } = await openDialog();
    fixture.componentRef.setInput('listedRepositories', [web]);
    await submit(web.repository);
    expect(add).not.toHaveBeenCalled();
    expect(dialog()!.textContent).toContain('This project already has this repository.');
  });

  it('sends no request for an empty URL', async () => {
    const { add, dialog, submit } = await openDialog();
    await submit(' ');
    expect(add).not.toHaveBeenCalled();
    expect(buttonIn(dialog()!, 'Add and sync')?.disabled).toBe(true);
  });

  it('marks a wrong URL only after the field loses focus', async () => {
    const { fixture, dialog, enterUrl, list } = await openDialog();
    const field = await enterUrl('git');
    expect(dialog()!.querySelector('[role="alert"]')).toBeNull();
    field.dispatchEvent(new Event('blur'));
    await settled(fixture);
    expect(dialog()!.querySelector('[role="alert"]')).not.toBeNull();
    expect(list).toHaveBeenCalledTimes(1);
  });

  it('asks which connections fit after a pause in typing a valid URL', async () => {
    const { enterUrlAndPause, list } = await openDialog();
    await enterUrlAndPause('git');
    await enterUrlAndPause(web.repository);
    expect(list.mock.calls.map(([, repository]) => repository)).toEqual([undefined, web.repository]);
  });

  it('selects the only connection that fits and drops it for another URL', async () => {
    const fitting = { ...connection('c1', 'Acme GitHub'), repository_fit: { fits: true, can_be_selected: true } };
    const other = { ...connection('c2', 'Acme Gitea'), repository_fit: { fits: false, can_be_selected: false } };
    const { add, dialog, enterUrl, enterUrlAndPause, submit } = await openDialog(of([fitting, other]));
    await enterUrlAndPause(web.repository);
    expect(dialog()!.textContent).toContain('Acme GitHub');
    await enterUrl('https://git.example.com/acme/tools');
    expect(dialog()!.textContent).toContain('Automatic by Git host');
    await submit('https://git.example.com/acme/tools');
    expect(add).toHaveBeenCalledWith('acme', 'https://git.example.com/acme/tools', null);
  });

  it('keeps a manually picked connection for another URL', async () => {
    const fitting = { ...connection('c1', 'Acme GitHub'), repository_fit: { fits: true, can_be_selected: true } };
    const other = { ...connection('c2', 'Acme GitHub mirror'), repository_fit: { fits: false, can_be_selected: true } };
    const { fixture, add, enterUrlAndPause, submit } = await openDialog(of([fitting, other]));
    await enterUrlAndPause('https://github.com/acme/w');
    await chooseOption(fixture, 'project-repository-add-connection', 'Acme GitHub mirror');
    await submit(web.repository);
    expect(add).toHaveBeenCalledWith('acme', web.repository, 'c2');
  });

  it('warns when no connection fits the repository', async () => {
    const other = { ...connection('c2', 'Acme Gitea'), repository_fit: { fits: false, can_be_selected: false } };
    const { dialog, enterUrlAndPause } = await openDialog(of([other]));
    await enterUrlAndPause(web.repository);
    expect(dialog()!.textContent).toContain('No matching connection for this repository.');
  });

  it('links to the Git host connections and the fields of the file', async () => {
    const { dialog } = await openDialog();
    expect(dialog()!.querySelector('a[href$="tasks-in-gradient-toml/#fields"]')).not.toBeNull();
    expect(dialog()!.querySelector('a[href="/project/acme/git-host-connections"]')).not.toBeNull();
  });
});
