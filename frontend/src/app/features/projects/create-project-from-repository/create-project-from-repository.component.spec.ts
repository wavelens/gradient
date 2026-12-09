/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { Router, provideRouter } from '@angular/router';
import { By } from '@angular/platform-browser';
import { of } from 'rxjs';
import { CreateProjectDialogComponent } from '@shared/forms';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { ProjectsService } from '@core/services/projects.service';
import { TasksService } from '@core/services/tasks.service';
import { TeamsService } from '@core/services/teams.service';
import { CreateProjectFromRepositoryComponent } from './create-project-from-repository.component';

function render(canCreate = true) {
  TestBed.configureTestingModule({
    imports: [CreateProjectFromRepositoryComponent],
    providers: [
      provideRouter([]),
      { provide: AuthService, useValue: { isAuthenticated: () => true, user: () => ({ superuser: false }) } },
      { provide: ConfigService, useValue: { createProject: 'everyone', canCreate: () => canCreate } },
      { provide: ProjectsService, useValue: { createProject: vi.fn(), checkProjectNameAvailable: () => of(true) } },
      { provide: TasksService, useValue: {} },
      { provide: TeamsService, useValue: { list: () => of([]) } },
    ],
  });
  const fixture = TestBed.createComponent(CreateProjectFromRepositoryComponent);
  fixture.detectChanges();
  return { fixture, root: fixture.nativeElement as HTMLElement };
}

function dialog(fixture: ReturnType<typeof render>['fixture']): CreateProjectDialogComponent {
  return fixture.debugElement.query(By.directive(CreateProjectDialogComponent)).componentInstance;
}

describe('CreateProjectFromRepositoryComponent', () => {
  it('leads with the repository URL and keeps an empty project as the second choice', () => {
    const { root } = render();
    expect(root.querySelector('app-add-repository #add-repository-url')).not.toBeNull();
    const empty = Array.from(root.querySelectorAll('button')).find((b) => b.textContent?.includes('Create empty project'));
    expect(empty?.getAttribute('severity')).toBe('secondary');
  });

  it('opens the empty project dialog on this page and then the created project', () => {
    const { fixture, root } = render();
    Array.from(root.querySelectorAll('button')).find((b) => b.textContent?.includes('Create empty project'))!.click();
    fixture.detectChanges();
    expect(dialog(fixture).visible()).toBe(true);
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
    dialog(fixture).created.emit('acme');
    expect(String(navigate.mock.calls[0][0])).toBe('/project/acme');
  });

  it('tells a user without permission to create projects whom to ask instead of offering any form', () => {
    const { root } = render(false);
    expect(root.querySelector('app-add-repository')).toBeNull();
    expect(root.textContent).not.toContain('Create empty project');
    expect(root.textContent).toContain('Ask a project administrator to add this account to a project.');
  });
});
