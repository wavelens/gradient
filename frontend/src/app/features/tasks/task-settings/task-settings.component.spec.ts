/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, convertToParamMap, provideRouter } from '@angular/router';
import { taskAccessData } from '@core/resolvers/access-route.testing';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { EMPTY, NEVER, Observable, of, throwError } from 'rxjs';
import { vi } from 'vitest';
import { TaskSettingsComponent } from './task-settings.component';
import { TasksService } from '@core/services/tasks.service';
import { ProjectsService } from '@core/services/projects.service';
import { AccessState } from '@core/models/access.model';
import type { Permission, TaskKind, TransferSkipped } from '@core/models';
import { ConfigService } from '@core/services/config.service';
import { NotifyService } from '@core/services/notify.service';
import { ApiError } from '@core/services/api.service';
import { ConfirmService, type ConfirmRequest } from '@shared/confirm';

type AccessCase = { managed: boolean; canEdit: boolean; canTrigger?: boolean };

function asAccess(c: AccessCase): AccessState {
  return { managed: c.managed, canEdit: c.canEdit, canTrigger: c.canTrigger ?? c.canEdit };
}

function taskFor(c: AccessCase) {
  return {
    id: 'p',
    project: 'acme',
    name: 'demo',
    display_name: 'Demo',
    description: '',
    repository: 'git@example.org:demo.git',
    wildcard: 'packages.x86_64-linux.**',
    active: true,
    force_evaluation: false,
    keep_evaluations: 30,
    concurrency: 'soft_abort' as const,
    wait_for_workers: false,
    retry_failed_builds: true,
    sign_outputs: true,
    multi_node_evaluation: false,
    exec_enabled: false,
    only_evaluate: false,
    restrict_evaluation_fetches: false,
    extra_allowed_uri_prefixes: [],
    auto_learn_wildcards: [],
    enable_compile_cache: false,
    skip_path_rules: [],
    managed: c.managed,
    can_edit: c.canEdit,
    can_trigger: c.canTrigger ?? c.canEdit,
    permissions: (c.canEdit ? ['editTask', 'createTask'] : []) as Permission[],
    branches: [null, 'main'],
    kind: 'build_only' as TaskKind,
    channel_branch: null as string | null,
    source_repository: null as string | null,
  };
}

function activatedRouteStub(c: AccessCase, enableNixChannels = false): ActivatedRoute {
  const data = { projectAccess: { project: { name: 'acme', enable_nix_channels: enableNixChannels } } };
  return {
    snapshot: { paramMap: convertToParamMap({ project: 'acme', task: 'demo' }), data },
    data: of(data),
    parent: { data: of(taskAccessData(asAccess(c), taskFor(c))) },
  } as unknown as ActivatedRoute;
}

function findByText(root: HTMLElement, text: string): HTMLElement | null {
  const target = text.toLowerCase();
  return (Array.from(root.querySelectorAll('button')) as HTMLElement[]).find(
    (el) => (el.textContent ?? '').trim().toLowerCase().includes(target),
  ) ?? null;
}

function setup(
  c: AccessCase,
  checkRepository: (...args: unknown[]) => Observable<string> = () => of('abc1234def5678'),
  updateTask: (...args: unknown[]) => Observable<string> = () => of('ok'),
  execEnabled = false,
  enableNixChannels = false,
  task: ReturnType<typeof taskFor> = taskFor(c),
): ComponentFixture<TaskSettingsComponent> {
  TestBed.configureTestingModule({
    imports: [TaskSettingsComponent],
    providers: [
      provideRouter([]),
      provideHttpClient(),
      provideHttpClientTesting(),
      { provide: ActivatedRoute, useValue: activatedRouteStub(c, enableNixChannels) },
      {
        provide: TasksService,
        useValue: { getTaskInfo: () => of(task), checkRepository, updateTask },
      },
      {
        provide: ProjectsService,
        useValue: {
          getProject: () => of({ id: 'o', display_name: 'Acme' }),
          getSSHKey: () => of('ssh-ed25519 AAAA acme@gradient'),
        },
      },
    ],
  });
  TestBed.inject(ConfigService).execEnabled = execEnabled;
  const fixture = TestBed.createComponent(TaskSettingsComponent);
  fixture.detectChanges();
  return fixture;
}

describe('TaskSettingsComponent - task kind', () => {
  const editor = { managed: false, canEdit: true };

  it('shows no kind choice for a build task while the project has Nix channels off', () => {
    const fixture = setup(editor);
    expect((fixture.nativeElement as HTMLElement).querySelector('[data-testid="task-kind"]')).toBeNull();
  });

  it('keeps the kind choice for a channel task after the project turned Nix channels off', async () => {
    const fixture = setup(editor, undefined, undefined, false, false, { ...taskFor(editor), kind: 'build_and_publish_channel', channel_branch: 'main' });
    await fixture.whenStable();
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;
    expect(root.querySelector('[data-testid="task-kind"] [aria-checked="true"]')?.textContent?.trim()).toBe('Build and publish channel');
    expect(root.querySelector<HTMLInputElement>('#task-channel-branch')?.value).toBe('main');
  });

  it('sends kind and channel branch together when the task becomes a channel task', () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask, false, true);
    const comp = fixture.componentInstance;
    comp.formData.kind = 'build_and_publish_channel';
    expect(comp.saveBlockedReason).not.toBeNull();
    comp.formData.channel_branch = ' main ';
    comp.saveSettings();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { kind: 'build_and_publish_channel', channel_branch: 'main' });
  });

  it('sends only sign_outputs when output signing is turned off', () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask);
    fixture.componentInstance.formData.sign_outputs = false;
    fixture.componentInstance.saveSettings();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { sign_outputs: false });
  });

  it('sends only enable_compile_cache after a click on Enable Compile Cache', async () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask);
    await fixture.whenStable();
    fixture.detectChanges();
    const component = fixture.componentInstance;
    const checkbox = (fixture.nativeElement as HTMLElement).querySelector<HTMLInputElement>('#task-enable-compile-cache')!;
    expect(checkbox.checked).toBe(false);
    expect(component.unsaved.changed()).toBe(false);
    checkbox.click();
    fixture.detectChanges();
    expect(component.unsaved.changed()).toBe(true);
    component.saveSettings();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { enable_compile_cache: true });
  });
});

describe('TaskSettingsComponent - access gating', () => {
  it('hides Save Changes when access is read-only', () => {
    const fixture = setup({ managed: false, canEdit: false, canTrigger: false });
    expect(findByText(fixture.nativeElement, 'save changes')).toBeNull();
  });

  it('hides Save Changes when task is state-managed', () => {
    const fixture = setup({ managed: true, canEdit: true, canTrigger: true });
    expect(fixture.nativeElement.querySelector('app-settings-access-state-badge')?.textContent).toContain('server configuration');
    expect(findByText(fixture.nativeElement, 'save changes')).toBeNull();
  });

  it('hides Delete Task under read-only access', () => {
    const fixture = setup({ managed: false, canEdit: false, canTrigger: false });
    expect(findByText(fixture.nativeElement, 'delete task')).toBeNull();
  });

  it('hides the Danger Zone when managed', () => {
    const fixture = setup({ managed: true, canEdit: true, canTrigger: true });
    expect(findByText(fixture.nativeElement, 'delete task')).toBeNull();
    expect(findByText(fixture.nativeElement, 'transfer ownership')).toBeNull();
  });

  it('says the name is part of the URL and points to the rename in the Danger Zone', () => {
    const fixture = setup({ managed: false, canEdit: true, canTrigger: true });
    const field = (fixture.nativeElement as HTMLElement).querySelector('#task-name')?.closest('gr-form-field');
    expect(field?.textContent).toContain('Rename the name in the Danger Zone.');
  });

  it('keeps Rename visible but disabled when managed', () => {
    const fixture = setup({ managed: true, canEdit: true, canTrigger: true });
    const rename = (fixture.nativeElement as HTMLElement).querySelector<HTMLButtonElement>('app-rename-url-name button');
    expect(rename?.disabled).toBe(true);
    expect((fixture.nativeElement as HTMLElement).textContent).toContain('state file');
  });

  it('renames through the task PATCH and opens the settings under the new name', () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup({ managed: false, canEdit: true }, undefined, updateTask);
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
    const component = fixture.componentInstance as unknown as {
      renameTask: (name: string) => unknown;
      afterRenameRememberDisplayNameForBreadcrumbsAndNavigateToNewSettingsUrl: (name: string) => void;
    };
    component.renameTask('renamed');
    component.afterRenameRememberDisplayNameForBreadcrumbsAndNavigateToNewSettingsUrl('renamed');
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { name: 'renamed' });
    expect(String(navigate.mock.calls[0][0])).toBe('/project/acme/task/renamed/settings');
  });

  it('describes the active status by what triggers do', () => {
    const fixture = setup({ managed: false, canEdit: true });
    expect(fixture.nativeElement.textContent).toContain('Triggers start an evaluation.');
  });
});

describe('TaskSettingsComponent - repository', () => {
  it('links to the Repository page for the URL, key, events and status', () => {
    const fixture = setup({ managed: false, canEdit: true });
    const root = fixture.nativeElement as HTMLElement;
    expect(root.querySelector('#task-repo')).toBeNull();
    const link = Array.from(root.querySelectorAll('a')).find((a) => a.getAttribute('href') === '/project/acme/task/demo/repository');
    expect(link).toBeDefined();
  });
});

describe('TaskSettingsComponent - validation and unsaved edits', () => {
  const editor = { managed: false, canEdit: true };

  async function typeInto(fixture: ComponentFixture<TaskSettingsComponent>, selector: string, value: string) {
    await fixture.whenStable();
    const input = (fixture.nativeElement as HTMLElement).querySelector(selector) as HTMLInputElement;
    input.value = value;
    input.dispatchEvent(new Event('input'));
    fixture.detectChanges();
    await fixture.whenStable();
    fixture.detectChanges();
  }

  const save = (fixture: ComponentFixture<TaskSettingsComponent>) =>
    findByText(fixture.nativeElement, 'save changes') as HTMLButtonElement;
  const fieldError = (fixture: ComponentFixture<TaskSettingsComponent>) =>
    (fixture.nativeElement as HTMLElement).querySelector('.field-error')?.textContent?.trim() ?? '';

  it('disables Save without a hint while nothing changed', () => {
    const fixture = setup(editor);
    expect(save(fixture).disabled).toBe(true);
    expect((fixture.nativeElement as HTMLElement).querySelector('.save-hint')).toBeNull();
  });

  it.each(['0', '-5', '1.5'])('refuses %s evaluations to keep without sending it', async (value) => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask);
    await typeInto(fixture, '#task-keep', value);
    expect(fieldError(fixture)).toContain('1 or higher');
    expect(save(fixture).disabled).toBe(true);
    fixture.componentInstance.saveSettings();
    expect(updateTask).not.toHaveBeenCalled();
  });

  it('marks a number above the server limit on the field without sending it', async () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask);
    TestBed.inject(ConfigService).maxKeepEvaluationsPerTask = 30;
    await typeInto(fixture, '#task-keep', '100000');
    expect(fieldError(fixture)).toBe('This server can keep at most 30 evaluations per task.');
    fixture.componentInstance.saveSettings();
    expect(updateTask).not.toHaveBeenCalled();
  });

  it('refuses an empty number of evaluations instead of saving null', async () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask);
    await typeInto(fixture, '#task-keep', '');
    expect(fieldError(fixture)).toContain('number of evaluations');
    fixture.componentInstance.saveSettings();
    expect(updateTask).not.toHaveBeenCalled();
  });

  it('marks an invalid wildcard on the field and focuses it instead of saving', async () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask);
    Element.prototype.scrollIntoView = vi.fn();
    await typeInto(fixture, '#task-wildcard', 'packages.#');
    expect(fieldError(fixture)).toContain("can't use #");
    fixture.componentInstance.saveSettings();
    fixture.detectChanges();
    await fixture.whenStable();
    expect(updateTask).not.toHaveBeenCalled();
    expect(document.activeElement?.id).toBe('task-wildcard');
  });

  it('refuses an empty display name', async () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask);
    await typeInto(fixture, '#task-display', '  ');
    expect(fieldError(fixture)).toContain('display name');
    fixture.componentInstance.saveSettings();
    expect(updateTask).not.toHaveBeenCalled();
  });

  it('sends only the changed fields when Enter is pressed in a field', async () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask);
    await typeInto(fixture, '#task-display', 'Renamed');
    const input = (fixture.nativeElement as HTMLElement).querySelector('#task-display') as HTMLInputElement;
    input.dispatchEvent(new KeyboardEvent('keyup', { key: 'Enter' }));
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', { display_name: 'Renamed' });
  });

  it('sends additional allowed URL prefixes as one entry per line', async () => {
    const updateTask = vi.fn(() => of('ok'));
    const fixture = setup(editor, undefined, updateTask);
    await fixture.whenStable();
    ((fixture.nativeElement as HTMLElement).querySelector('#task-restrict-evaluation-fetches') as HTMLInputElement).click();
    fixture.detectChanges();
    await typeInto(fixture, '#task-extra-allowed-uri-prefixes', 'https://example.com/archives\ngithub:');
    fixture.componentInstance.saveSettings();
    expect(updateTask).toHaveBeenCalledWith('acme', 'demo', {
      restrict_evaluation_fetches: true,
      extra_allowed_uri_prefixes: ['https://example.com/archives', 'github:'],
    });
  });

  it('shows a failed save beside Save Changes and scrolls it into view', async () => {
    const scroll = vi.fn();
    Element.prototype.scrollIntoView = scroll;
    const updateTask = vi.fn(() => throwError(() => new ApiError('branch does not exist', 400)));
    const fixture = setup(editor, undefined, updateTask);
    await typeInto(fixture, '#task-display', 'Renamed');
    fixture.componentInstance.saveSettings();
    fixture.detectChanges();
    await fixture.whenStable();
    const banner = (fixture.nativeElement as HTMLElement).querySelector('gr-message-banner');

    expect(banner?.textContent).toContain('branch does not exist');
    expect(banner?.parentElement?.querySelector('.gr-form-actions button')?.textContent).toContain('Save Changes');
    expect(scroll).toHaveBeenCalledWith({ block: 'nearest' });
  });

  it('reports a save with one toast and no banner', async () => {
    const fixture = setup(editor);
    const success = vi.spyOn(TestBed.inject(NotifyService), 'success');
    await typeInto(fixture, '#task-display', 'Renamed');
    fixture.componentInstance.saveSettings();
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;
    expect(success).toHaveBeenCalledWith('Task settings saved');
    expect(root.textContent).not.toContain('Changes saved.');
  });

  it('asks before leaving only with unsaved edits', async () => {
    const confirm = vi.fn(() => EMPTY);
    TestBed.overrideProvider(ConfirmService, { useValue: { confirm } });
    const fixture = setup(editor);
    expect(fixture.componentInstance.canDeactivate()).toBe(true);
    expect(confirm).not.toHaveBeenCalled();

    await typeInto(fixture, '#task-display', 'Renamed');
    expect(fixture.componentInstance.canDeactivate()).not.toBe(true);
    expect(confirm).toHaveBeenCalledOnce();
  });
});

describe('TaskSettingsComponent - write failures', () => {
  const admin = { managed: false, canEdit: true, canTrigger: true };
  const refused = new ApiError('You need admin rights on this project', 403);

  function tasks(): Record<string, unknown> {
    return TestBed.inject(TasksService) as unknown as Record<string, unknown>;
  }

  it('reports a failed deactivate with the server reason and frees the button', () => {
    const fixture = setup(admin);
    tasks()['deactivateTask'] = () => throwError(() => refused);
    const failure = vi.spyOn(TestBed.inject(NotifyService), 'failure');
    fixture.componentInstance.toggleActive();
    expect(failure).toHaveBeenCalledWith('Failed to deactivate task', refused);
    expect(fixture.componentInstance.toggling()).toBe(false);
  });

  it('reports a successful deactivate', () => {
    const fixture = setup(admin);
    tasks()['deactivateTask'] = () => of('ok');
    const success = vi.spyOn(TestBed.inject(NotifyService), 'success');
    fixture.componentInstance.toggleActive();
    expect(success).toHaveBeenCalledWith('Task deactivated');
  });

  it('asks first, naming the task, then deletes it and leaves the page', () => {
    const confirm = vi.fn((request: ConfirmRequest): Observable<unknown> => request.action());
    TestBed.overrideProvider(ConfirmService, { useValue: { confirm } });
    const fixture = setup(admin);
    const deleteTask = vi.fn(() => of('ok'));
    tasks()['deleteTask'] = deleteTask;
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
    findByText(fixture.nativeElement, 'delete task')!.click();
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Delete task', target: 'Demo (demo)' }));
    expect(deleteTask).toHaveBeenCalledWith('acme', 'demo', 0);
    expect(String(navigate.mock.calls.at(-1)?.[0])).toBe('/project/acme');
  });

  it('sends nothing when the delete is cancelled', () => {
    TestBed.overrideProvider(ConfirmService, { useValue: { confirm: vi.fn(() => EMPTY) } });
    const fixture = setup(admin);
    const deleteTask = vi.fn(() => of('ok'));
    tasks()['deleteTask'] = deleteTask;
    findByText(fixture.nativeElement, 'delete task')!.click();
    expect(deleteTask).not.toHaveBeenCalled();
  });

  it('sends one update when Save Changes is clicked twice', async () => {
    const updateTask = vi.fn(() => NEVER);
    const fixture = setup(admin, undefined, updateTask);
    await fixture.whenStable();
    const display = (fixture.nativeElement as HTMLElement).querySelector('#task-display') as HTMLInputElement;
    display.value = 'Renamed';
    display.dispatchEvent(new Event('input'));
    fixture.detectChanges();
    const save = findByText(fixture.nativeElement, 'save changes') as HTMLButtonElement;
    save.click();
    fixture.detectChanges();
    save.click();
    expect(updateTask).toHaveBeenCalledOnce();
  });

  it('opens the moved task at once, so no delayed redirect can overtake a later click', () => {
    vi.useFakeTimers();
    try {
      const fixture = setup(admin);
      tasks()['transferOwnership'] = () => of<TransferSkipped>({ conflicting_license_ids: [], reader_conflict_patterns: [], missing_file_patterns: [] });
      const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
      const success = vi.spyOn(TestBed.inject(NotifyService), 'success');
      const component = fixture.componentInstance;
      component.showTransferDialog.set(true);
      component.transferProjectName = 'other';
      component.transferOwnership();

      expect(component.showTransferDialog()).toBe(false);
      expect(success).toHaveBeenCalledWith('Task transferred to other');
      expect(navigate).toHaveBeenCalledOnce();
      expect(String(navigate.mock.calls[0][0])).toBe('/project/other/task/demo');
      vi.advanceTimersByTime(5000);
      expect(navigate).toHaveBeenCalledOnce();
    } finally {
      vi.useRealTimers();
    }
  });

  it('names what the target project kept before it opens the moved task', async () => {
    const fixture = setup(admin);
    const skipped: TransferSkipped = {
      conflicting_license_ids: ['LicenseRef-Acme-Firmware'], reader_conflict_patterns: [], missing_file_patterns: ['*.acme'], conflicting_package_names: ['ring', 'zlib'],
    };
    tasks()['transferOwnership'] = () => of(skipped);
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
    const component = fixture.componentInstance;
    component.showTransferDialog.set(true);
    component.transferProjectName = 'other';
    component.transferOwnership();
    fixture.detectChanges();
    const dialog = document.body.querySelector('.gr-dialog')!;
    expect([...dialog.querySelectorAll('h3')].map((title) => [title.textContent, title.nextElementSibling?.textContent])).toEqual([
      ['Licenses kept from the target project', 'LicenseRef-Acme-Firmware'],
      ['Package answers kept from the target project', 'ring, zlib'],
      ['File patterns not copied', '*.acme'],
    ]);
    expect(navigate).not.toHaveBeenCalled();
    [...dialog.querySelectorAll('button')].find((button) => button.textContent?.includes('Open task'))!.click();
    fixture.detectChanges();
    await vi.waitFor(() => expect(String(navigate.mock.calls[0]?.[0])).toBe('/project/other/task/demo'));
    expect(navigate).toHaveBeenCalledOnce();
  });

  it('offers the other unmanaged projects by display name as transfer targets', () => {
    const fixture = setup(admin);
    const project = (name: string, display_name: string, managed = false) => ({ name, display_name, managed });
    (TestBed.inject(ProjectsService) as unknown as Record<string, unknown>)['getProjects'] = () =>
      of({ items: [project('acme', 'Acme'), project('other', 'Other Team'), project('nix', 'Nix Managed', true)] });
    const component = fixture.componentInstance;
    component.openTransferOwnershipDialogAndLoadTargetProjects();
    expect(component.showTransferDialog()).toBe(true);
    expect(component.transferTargetProjectOptions()).toEqual([{ label: 'Other Team (other)', value: 'other' }]);
    fixture.detectChanges();
    const transferredTask = document.body.querySelector('.gr-dialog gr-entity-name');
    expect(transferredTask?.querySelector('.entity-name__display')?.textContent).toBe('Demo');
    expect(transferredTask?.querySelector('.entity-name__slug')?.textContent).toBe('demo');
  });

  it('shows a refused transfer inside the open dialog, not on the page', () => {
    const fixture = setup(admin);
    tasks()['transferOwnership'] = () => throwError(() => new ApiError('Project not found', 404));
    const component = fixture.componentInstance;
    component.showTransferDialog.set(true);
    component.transferProjectName = 'nowhere';
    fixture.detectChanges();
    component.transferOwnership();
    fixture.detectChanges();

    expect(component.showTransferDialog()).toBe(true);
    expect(document.body.querySelector('.gr-dialog gr-message-banner')?.textContent).toContain('Project not found');
    expect((fixture.nativeElement as HTMLElement).textContent).not.toContain('Project not found');
  });
});

describe('TaskSettingsComponent - duplicate task', () => {
  const admin = { managed: false, canEdit: true, canTrigger: true };

  it('offers Duplicate task only to members who can create tasks', () => {
    expect(findByText(setup(admin).nativeElement, 'duplicate task')).not.toBeNull();
    TestBed.resetTestingModule();
    expect(findByText(setup({ managed: false, canEdit: false }).nativeElement, 'duplicate task')).toBeNull();
  });

  it('keeps the active state and the copy for another branch as two rows of one Management section', () => {
    const root = setup(admin).nativeElement as HTMLElement;
    const section = Array.from(root.querySelectorAll('gr-settings-section')).find((s) => s.querySelector('h2')?.textContent?.trim() === 'Management');
    const rows = Array.from(section?.querySelectorAll('gr-row') ?? []).map((row) => row.textContent?.replace(/\s+/g, ' ').trim());
    expect(rows).toEqual([expect.stringMatching(/^Active Triggers start an evaluation\..*Deactivate$/), expect.stringMatching(/^Copy for another branch.*Duplicate task$/)]);
    expect(root.textContent?.match(/Duplicate task/g)).toHaveLength(1);
  });

  it('copies the task onto the chosen branch and opens the copy', () => {
    const fixture = setup(admin);
    const duplicateTask = vi.fn(() => of({ id: 'new-id', name: 'demo-release', url: '' }));
    (TestBed.inject(TasksService) as unknown as Record<string, unknown>)['duplicateTask'] = duplicateTask;
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
    const component = fixture.componentInstance;
    component.openDuplicateTaskDialogWithPrefilledFields();
    expect(component.copiedTaskForm.branch).toBe('main');

    component.copiedTaskForm = { display_name: 'Demo release ', name: 'demo-release', branch: '' };
    component.sendDuplicateRequestAndNavigateToNewTask();
    expect(duplicateTask).not.toHaveBeenCalled();
    expect(component.branchError).toBe('Enter a branch for the new task.');

    component.copiedTaskForm.branch = ' release ';
    component.sendDuplicateRequestAndNavigateToNewTask();
    expect(duplicateTask).toHaveBeenCalledWith('acme', 'demo', { name: 'demo-release', display_name: 'Demo release', branch: 'release' });
    expect(component.showCopyTaskToBranchDialog()).toBe(false);
    expect(String(navigate.mock.calls.at(-1)?.[0])).toBe('/project/acme/task/demo-release');
  });

  it('keeps the dialog open with the server reason when the copy is refused', () => {
    const fixture = setup(admin);
    (TestBed.inject(TasksService) as unknown as Record<string, unknown>)['duplicateTask'] = () => throwError(() => new ApiError('Task name already exists', 409));
    const component = fixture.componentInstance;
    component.openDuplicateTaskDialogWithPrefilledFields();
    component.copiedTaskForm = { display_name: 'Copy', name: 'copy', branch: 'release' };
    component.sendDuplicateRequestAndNavigateToNewTask();
    expect(component.showCopyTaskToBranchDialog()).toBe(true);
    expect(component.duplicateTaskDialogErrorMessage()).toBe('Task name already exists');
  });
});

describe('TaskSettingsComponent - old evaluations', () => {
  const admin: AccessCase = { managed: false, canEdit: true };
  afterEach(() => TestBed.resetTestingModule());

  function arm(fixture: ComponentFixture<TaskSettingsComponent>, confirmed = true) {
    const deleteTaskEvaluationsBeforeDate = vi.fn(() => of(3));
    Object.assign(TestBed.inject(TasksService), { deleteTaskEvaluationsBeforeDate });
    const confirm = vi.spyOn(TestBed.inject(ConfirmService), 'confirm')
      .mockImplementation(((request: ConfirmRequest) => (confirmed ? request.action() : EMPTY)) as ConfirmService['confirm']);
    const success = vi.spyOn(TestBed.inject(NotifyService), 'success');
    const date = (fixture.nativeElement as HTMLElement).querySelector<HTMLInputElement>('#task-delete-before')!;
    date.value = '2026-11-01';
    date.dispatchEvent(new Event('input'));
    fixture.detectChanges();
    return { deleteTaskEvaluationsBeforeDate, confirm, success };
  }

  function deleteButton(fixture: ComponentFixture<TaskSettingsComponent>): HTMLButtonElement {
    return (fixture.nativeElement as HTMLElement).querySelector<HTMLButtonElement>('.delete-before button')!;
  }

  it('asks first, naming the date, then deletes and reports the count', () => {
    const fixture = setup(admin);
    const { deleteTaskEvaluationsBeforeDate, confirm, success } = arm(fixture);
    deleteButton(fixture).click();
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Delete Old Evaluations', consequence: expect.stringContaining('2026-11-01') }));
    expect(deleteTaskEvaluationsBeforeDate).toHaveBeenCalledWith('acme', 'demo', '2026-11-01T00:00:00.000Z');
    expect(success).toHaveBeenCalledWith('Deleted 3 evaluations');
  });

  it('sends nothing when the confirmation is cancelled', () => {
    const fixture = setup(admin);
    const { deleteTaskEvaluationsBeforeDate } = arm(fixture, false);
    deleteButton(fixture).click();
    expect(deleteTaskEvaluationsBeforeDate).not.toHaveBeenCalled();
  });

  it('keeps the delete button disabled until a date is picked', () => {
    const fixture = setup(admin);
    expect(deleteButton(fixture).getAttribute('aria-disabled') ?? String(deleteButton(fixture).disabled)).toBe('true');
  });

  it('hides the row under read-only access', () => {
    const fixture = setup({ managed: false, canEdit: false });
    expect((fixture.nativeElement as HTMLElement).querySelector('.delete-before')).toBeNull();
  });

  it('names the instance limit under Keep Evaluations', () => {
    const fixture = setup(admin);
    TestBed.inject(ConfigService).maxKeepEvaluationsPerTask = 50;
    fixture.componentRef.changeDetectorRef.markForCheck();
    fixture.detectChanges();
    const field = (fixture.nativeElement as HTMLElement).querySelector('#task-keep')!.closest('gr-form-field')!;
    expect(field.querySelector('.hint')?.textContent).toContain('Instance limit: 50');
  });
});

describe('TaskSettingsComponent - task defined in gradient.toml', () => {
  const editor = { managed: false, canEdit: true };

  async function definedInRepo(active = true) {
    const fixture = setup(editor, undefined, undefined, false, false, { ...taskFor(editor), source_repository: 'r1', active });
    await fixture.whenStable();
    fixture.detectChanges();
    return fixture.nativeElement as HTMLElement;
  }

  it('locks the values from the file and keeps the other settings editable', async () => {
    const root = await definedInRepo();
    expect(root.querySelector('[data-testid="defined-in-repository"]')).not.toBeNull();
    expect(root.querySelectorAll('[aria-label="Set in gradient.toml"]').length).toBe(5);
    for (const locked of ['#task-display', '#task-desc', '#task-only-evaluate', '#task-enable-compile-cache']) {
      expect(root.querySelector<HTMLInputElement>(locked)?.disabled, locked).toBe(true);
    }
    expect(root.querySelector<HTMLInputElement>('#task-keep')?.disabled).toBe(false);
  });

  it('offers no rename, transfer, deactivation or deletion while the file contains the task', async () => {
    const root = await definedInRepo();
    for (const action of ['rename', 'transfer ownership', 'deactivate', 'delete task']) {
      const button = findByText(root, action) as HTMLButtonElement | null;
      expect(button?.disabled ?? true, action).toBe(true);
    }
  });

  it('offers the deletion but no activation after the file dropped the task', async () => {
    const root = await definedInRepo(false);
    expect(findByText(root, 'delete task')).not.toBeNull();
    expect(findByText(root, 'activate')).toBeNull();
  });
});
