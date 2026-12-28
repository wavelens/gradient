/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { NEVER, Observable, Subject, of, throwError } from 'rxjs';
import { vi } from 'vitest';
import { ProjectTaskRepositorySummary } from '@core/models';
import { ProjectGitRepositoryService } from '@core/services/project-git-repository.service';
import { settled, web } from './project-repository.testing';
import { SyncFailedBannerComponent } from './sync-failed-banner.component';

async function render(
  list: (project: string) => Observable<ProjectTaskRepositorySummary[]>,
): Promise<ComponentFixture<SyncFailedBannerComponent>> {
  TestBed.configureTestingModule({
    imports: [SyncFailedBannerComponent],
    providers: [provideRouter([]), { provide: ProjectGitRepositoryService, useValue: { list } }],
  });
  const fixture = TestBed.createComponent(SyncFailedBannerComponent);
  fixture.componentRef.setInput('projectUrlName', 'acme');
  await settled(fixture);
  return fixture;
}

function bannerIn(fixture: ComponentFixture<SyncFailedBannerComponent>): HTMLElement | null {
  return (fixture.nativeElement as HTMLElement).querySelector('[data-testid="sync-failed-banner"]');
}

describe('SyncFailedBannerComponent', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('names the only repository with a failed sync and links to its page', async () => {
    const failed = { ...web, id: 'r2', repository: 'https://github.com/acme/docs.git', last_sync_failed: true };
    const banner = bannerIn(await render(() => of([web, failed])));
    const link = banner?.querySelector('a');
    expect(banner?.textContent).toContain('failed for acme/docs.');
    expect(link?.textContent).toBe('Open repository');
    expect(link?.getAttribute('href')).toBe('/project/acme/repositories/r2');
  });

  it('links to the list after a failed sync of more than one repository', async () => {
    const failed = ['r1', 'r2'].map((id) => ({ ...web, id, last_sync_failed: true }));
    const banner = bannerIn(await render(() => of(failed)));
    expect(banner?.textContent).toContain('failed for acme/web, acme/web.');
    expect(banner?.querySelector('a')?.getAttribute('href')).toBe('/project/acme/repositories');
  });

  it('stays hidden without a failed sync or without the list', async () => {
    expect(bannerIn(await render(() => of([web])))).toBeNull();
    TestBed.resetTestingModule();
    expect(bannerIn(await render(() => throwError(() => new Error('offline'))))).toBeNull();
  });

  it('drops the names of the earlier project when the list of the new project fails to load', async () => {
    const failed = { ...web, last_sync_failed: true };
    const fixture = await render((project) => (project === 'acme' ? of([failed]) : throwError(() => new Error('offline'))));
    expect(bannerIn(fixture)).not.toBeNull();
    fixture.componentRef.setInput('projectUrlName', 'other');
    await settled(fixture);
    expect(bannerIn(fixture)).toBeNull();
  });

  it('ignores a late periodic answer for the earlier project', async () => {
    vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible');
    const lateAnswer = new Subject<ProjectTaskRepositorySummary[]>();
    const list = vi.fn((project: string): Observable<ProjectTaskRepositorySummary[]> => (project === 'acme' ? lateAnswer : NEVER));
    list.mockReturnValueOnce(of([]));
    const fixture = await render(list);
    vi.advanceTimersByTime(60_000);
    expect(list).toHaveBeenCalledTimes(2);
    fixture.componentRef.setInput('projectUrlName', 'other');
    await settled(fixture);
    lateAnswer.next([{ ...web, last_sync_failed: true }]);
    await settled(fixture);
    expect(bannerIn(fixture)).toBeNull();
  });
});
