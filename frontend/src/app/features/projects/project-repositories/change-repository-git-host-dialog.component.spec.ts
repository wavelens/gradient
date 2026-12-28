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
import { ChangeRepositoryGitHostDialogComponent } from './change-repository-git-host-dialog.component';
import { buttonIn, chooseOption, connection, settled, web } from './project-repository.testing';

const SELECT = 'project-repository-connection';
const docs: ProjectTaskRepositorySummary = { ...web, id: 'r2', repository: 'https://github.com/acme/docs', git_host_connection: 'c2' };

async function openDialog(list: (owner: unknown, repository: string) => Observable<GitHostConnectionSummary[]> = () => of([connection('c1', 'Acme GitHub'), connection('c2', 'Backup GitHub')])) {
  const setGitRepoHostConnection = vi.fn((): Observable<ProjectTaskRepositorySummary> => of(web));
  TestBed.configureTestingModule({
    imports: [ChangeRepositoryGitHostDialogComponent],
    providers: [
      provideRouter([]),
      { provide: ProjectGitRepositoryService, useValue: { setGitRepoHostConnection } },
      { provide: GitHostConnectionsApi, useValue: { list } },
    ],
  });
  const fixture = TestBed.createComponent(ChangeRepositoryGitHostDialogComponent);
  fixture.componentRef.setInput('projectUrlName', 'acme');
  fixture.componentRef.setInput('repository', web);
  const saved = vi.fn();
  fixture.componentInstance.repositorySaved.subscribe(saved);
  await settled(fixture);
  const dialog = () => document.querySelector<HTMLElement>('[role="dialog"]');
  return { fixture, setGitRepoHostConnection, saved, dialog };
}

describe('ChangeRepositoryGitHostDialogComponent', () => {
  it('shows the current connection and saves only a different one', async () => {
    const { fixture, setGitRepoHostConnection, saved, dialog } = await openDialog();
    expect(document.getElementById(SELECT)!.textContent).toContain('Acme GitHub');
    expect(buttonIn(dialog()!, 'Save')!.disabled).toBe(true);

    await chooseOption(fixture, SELECT, 'Backup GitHub');
    buttonIn(dialog()!, 'Save')!.click();
    await settled(fixture);
    expect(setGitRepoHostConnection).toHaveBeenCalledWith('acme', 'r1', 'c2');
    expect(saved).toHaveBeenCalledWith(web);
    expect(fixture.componentInstance.repository()).toBeNull();
  });

  it('removes the connection with the option for no connection', async () => {
    const { fixture, setGitRepoHostConnection, dialog } = await openDialog();
    await chooseOption(fixture, SELECT, 'No connection');
    buttonIn(dialog()!, 'Save')!.click();
    expect(setGitRepoHostConnection).toHaveBeenCalledWith('acme', 'r1', null);
  });

  it.each([
    { fitting: ['c1'], selected: 'Acme GitHub', savable: true },
    { fitting: ['c1', 'c2'], selected: 'No connection', savable: false },
    { fitting: [], selected: 'No connection', savable: false },
  ])('selects the only fitting connection of a repository without one: $fitting', async ({ fitting, selected, savable }) => {
    const connections = [connection('c1', 'Acme GitHub'), connection('c2', 'Backup GitHub')].map((option) => ({
      ...option,
      repository_fit: { fits: fitting.includes(option.id), can_be_selected: true, reason: null },
    }));
    const { fixture, dialog } = await openDialog(() => of(connections as unknown as GitHostConnectionSummary[]));
    fixture.componentRef.setInput('repository', { ...web, git_host_connection: null });
    await settled(fixture);
    expect(document.getElementById(SELECT)!.textContent).toContain(selected);
    expect(buttonIn(dialog()!, 'Save')!.disabled).toBe(!savable);
    expect(dialog()!.textContent?.includes('Suggested connection')).toBe(savable);
  });

  it('ignores a late answer for a repository that is no longer open', async () => {
    const answers: Record<string, Subject<GitHostConnectionSummary[]>> = { [web.repository]: new Subject(), [docs.repository]: new Subject() };
    const { fixture, dialog } = await openDialog((_, repository) => answers[repository]);
    expect(dialog()!.textContent).toContain('Loading connections...');
    fixture.componentRef.setInput('repository', docs);
    await settled(fixture);
    answers[docs.repository].next([connection('c2', 'Backup GitHub')]);
    answers[web.repository].next([connection('c1', 'Acme GitHub')]);
    await settled(fixture);
    expect(document.getElementById(SELECT)!.textContent).toContain('Backup GitHub');
  });

  it('shows why the connections failed to load and allows no save', async () => {
    const { dialog } = await openDialog(() => throwError(() => new ApiError('Connections are not available.', 500)));
    expect(dialog()!.textContent).toContain('Connections are not available.');
    expect(buttonIn(dialog()!, 'Save')!.disabled).toBe(true);
  });

  it('stays open with the reason after a refused save', async () => {
    const { fixture, setGitRepoHostConnection, saved, dialog } = await openDialog();
    setGitRepoHostConnection.mockReturnValue(throwError(() => new ApiError('This connection does not fit.', 400)));
    await chooseOption(fixture, SELECT, 'Backup GitHub');
    buttonIn(dialog()!, 'Save')!.click();
    await settled(fixture);
    expect(dialog()!.textContent).toContain('This connection does not fit.');
    expect(saved).not.toHaveBeenCalled();
    expect(buttonIn(dialog()!, 'Save')!.disabled).toBe(false);
  });
});
