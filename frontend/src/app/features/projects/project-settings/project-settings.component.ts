/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, OnInit, computed, inject, signal, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import { ActivatedRoute, Router, RouterModule } from '@angular/router';
import { FormsModule } from '@angular/forms';
import { Observable, concat, finalize, map, switchMap, toArray } from 'rxjs';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { ProjectsService } from '@core/services/projects.service';
import { NotifyService } from '@core/services/notify.service';
import { apiErrorMessage } from '@core/services/api.service';
import {
  BadgeComponent,
  ButtonComponent,
  CheckboxComponent,
  CopyFieldComponent,
  DialogComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  MessageBannerComponent,
  PageLayoutComponent,
  RowComponent,
  RowListComponent,
  SelectComponent,
  SettingsSectionComponent,
  SubmitDirective,
} from '@gradient/ui/ui';
import { LabelHelpComponent, formatEntityLabel } from '@shared/ui';
import { RelativeTimePipe, ServerTimestampToLocalDateTimePipe } from '@shared/text';
import { AccessService, ManagedDisableDirective, ServerConfigurationManagedLockButtonComponent, SettingsAccessStateBadgeComponent, requestIfProjectMember, isViewerProjectMember, injectSaveSettingsWithPrivateToPublicConfirmation } from '@shared/access';
import { ConfirmRequest, ConfirmService, confirmDeleteWithPublishedSboms } from '@shared/confirm';
import { RenameUrlNameComponent, maxDisplayNameCharacterCount, nameAvailability, splitLines, unsavedChanges } from '@shared/forms';
import { CanComponentDeactivate } from '@core/guards/unsaved-changes.guard';
import { GitHttpsCredentialResponse, GitSshHostKeyResponse, PatchProjectRequest, ProjectResponse, accessTo } from '@core/models';
import { injectProject } from '@core/resolvers/project-access.resolver';
import { links } from '@shared/routing';
import { ProjectSettingsNavigationComponent } from '../project-settings-navigation/project-settings-navigation.component';

interface ProjectForm {
  display_name: string;
  description: string;
  public: boolean;
  hide_build_requests: boolean;
  allow_exec_in_build_requests: boolean;
  enable_nix_channels: boolean;
  git_credential_hosts: string;
}

function getChangedHostKeyDialogText(
  key: GitSshHostKeyResponse,
  current: string,
): Pick<ConfirmRequest, 'title' | 'consequence' | 'confirmLabel'> & { success: string } {
  const refused = key.different_key_fingerprint;
  if (current === key.fingerprint) {
    return {
      title: 'Dismiss host key warning',
      consequence: refused
        ? `The saved key can now come from the Git server again. Fingerprint: ${current}. Another machine behind the same name can send the refused key ${refused} for a short time, for example after a DNS change. An attacker on the network path can send that key too. Choose Dismiss to keep the saved key and clear the warning.`
        : `The Git server does send the stored key again. The fingerprint is ${current}. Select Dismiss to keep the stored key and clear the warning.`,
      confirmLabel: 'Dismiss',
      success: 'Host key warning dismissed',
    };
  }
  const trust = { title: 'Trust new host key', confirmLabel: 'Trust', success: 'Host key saved' };
  if (refused && current === refused) {
    return {
      ...trust,
      consequence: `A fetch refused this key earlier. The Git server can now provide it. Fingerprint: ${current}. Compare the fingerprint to the public value of the Git host. Fetches for this project trust only this key from now on.`,
    };
  }
  if (refused) {
    return {
      ...trust,
      consequence: `The Git server sent a third key. Its fingerprint is ${current}. The fingerprint does not match the saved key or the refused key ${refused}. Compare the fingerprint with the public value from the Git host. Fetches for this project trust only this key from now on.`,
    };
  }
  return {
    ...trust,
    consequence: `The Git server's current key, with fingerprint ${current}. Compare the fingerprint with the value that the Git host publishes. Fetches for this project trust only this key from now on.`,
  };
}

@Component({
  selector: 'app-project-settings',
  standalone: true,
  imports: [
    LabelHelpComponent,
    RelativeTimePipe,
    ServerTimestampToLocalDateTimePipe,
    BadgeComponent,
    CommonModule,
    RouterModule,
    FormsModule,
    ButtonComponent,
    InputDirective,
    CopyFieldComponent,
    CheckboxComponent,
    DialogComponent,
    LoadStateComponent,
    ManagedDisableDirective, ServerConfigurationManagedLockButtonComponent, SettingsAccessStateBadgeComponent, ProjectSettingsNavigationComponent,
    PageLayoutComponent,
    FormFieldComponent,
    SettingsSectionComponent,
    MessageBannerComponent,
    RowComponent,
    SelectComponent,
    RowListComponent,
    SubmitDirective,
    RenameUrlNameComponent,
  ],
  templateUrl: './project-settings.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './project-settings.component.scss',
})
export class ProjectSettingsComponent implements OnInit, CanComponentDeactivate {
  protected readonly maxDisplayNameCharacterCount = maxDisplayNameCharacterCount;
  readonly visibilityOptions = [
    { label: 'Private', value: false },
    { label: 'Public', value: true },
  ];

  private route = inject(ActivatedRoute);
  private router = inject(Router);
  private projectsService = inject(ProjectsService);
  private resolvedProject = injectProject();
  private crumbs = inject(BreadcrumbsService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private saveSettingsWithPrivateToPublicConfirmation = injectSaveSettingsWithPrivateToPublicConfirmation();
  protected accessService = inject(AccessService);

  access = computed(() => accessTo(this.resolvedProject(), 'manageProjectSettings'));
  sshKeyAccess = computed(() => accessTo(this.resolvedProject(), 'manageSshKey'));
  deleteAccess = computed(() => accessTo(this.resolvedProject(), 'deleteProject'));
  isViewerProjectMember = computed(() => isViewerProjectMember(this.resolvedProject()));

  loading = signal(true);
  loadError = signal<unknown>(null);
  saving = signal(false);
  sshLoading = signal(true);
  sshError = signal<unknown>(null);
  generatingSSH = signal(false);
  sshHostKeysLoading = signal(true);
  gitSshHostKeysLoadError = signal<unknown>(null);
  hostKeyIdBeingScanned = signal<string | null>(null);
  httpsGitCredentialsLoading = signal(true);
  httpsGitCredentialsLoadError = signal<unknown>(null);

  project = signal<ProjectResponse | null>(null);
  sshKey = signal<string>('');
  sshHostKeys = signal<GitSshHostKeyResponse[]>([]);
  httpsGitCredentials = signal<GitHttpsCredentialResponse[]>([]);

  isHttpsGitCredentialDialogOpen = signal(false);
  replacing = signal(false);
  httpsCredentialDialogHost = signal('');
  httpsCredentialDialogUsername = signal('');
  httpsCredentialPasswordInput = signal('');
  isSavingHttpsCredential = signal(false);
  httpsCredentialSaveError = signal<string | null>(null);
  canSubmitHttpsCredentialDialog = computed(
    () =>
      !this.isSavingHttpsCredential() &&
      [this.httpsCredentialDialogHost(), this.httpsCredentialDialogUsername(), this.httpsCredentialPasswordInput()].every(
        (field) => field.trim() !== '',
      ),
  );

  saveError = signal<string | null>(null);

  projectName = '';
  breadcrumb = computed(() => this.crumbs.projectSettings(this.projectName));

  formData: ProjectForm = {
    display_name: '',
    description: '',
    public: false,
    hide_build_requests: false,
    allow_exec_in_build_requests: false,
    enable_nix_channels: false,
    git_credential_hosts: '',
  };
  private savedForm: ProjectForm = { ...this.formData };
  readonly unsaved = unsavedChanges(() => this.formData, 'Project Settings');

  get displayNameError(): string | null {
    return this.formData.display_name.trim() ? null : 'Enter a display name.';
  }

  get saveBlockedReason(): string | null {
    return this.displayNameError ? 'Fix the marked fields to save.' : null;
  }

  protected projectNameAvailability = nameAvailability((name) => this.projectsService.checkProjectNameAvailable(name));
  protected renameProject = (name: string) => this.projectsService.updateProject(this.projectName, { name });

  canDeactivate(): boolean | Observable<boolean> {
    return this.unsaved.canLeave();
  }

  afterRenameRememberDisplayNameForBreadcrumbsAndNavigateToNewSettingsUrl(name: string): void {
    const displayName = this.project()?.display_name;
    if (displayName) this.crumbs.rememberProject(name, displayName);
    this.router.navigateByUrl(links.projectPage(name, 'settings'), { replaceUrl: true });
  }

  ngOnInit(): void {
    this.projectName = this.route.snapshot.paramMap.get('project') || '';
    this.loadProject();
    this.loadSSHKey();
    this.loadSSHHostKeys();
    this.loadHTTPSGitCredentials();
  }

  loadProject(): void {
    this.loading.set(true);
    this.loadError.set(null);
    this.projectsService.getProject(this.projectName).subscribe({
      next: (project) => {
        this.project.set(project);
        this.crumbs.rememberProject(this.projectName, project.display_name);
        this.formData = {
          display_name: project.display_name,
          description: project.description,
          public: project.public,
          hide_build_requests: project.hide_build_requests,
          allow_exec_in_build_requests: project.allow_exec_in_build_requests,
          enable_nix_channels: project.enable_nix_channels,
          git_credential_hosts: project.git_credential_hosts?.join('\n') ?? '',
        };
        this.savedForm = { ...this.formData };
        this.unsaved.mark();
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  loadSSHKey(): void {
    this.sshLoading.set(true);
    this.sshError.set(null);
    requestIfProjectMember(this.resolvedProject(), () => this.projectsService.getSSHKey(this.projectName)).subscribe({
      next: (key) => {
        this.sshKey.set(key);
        this.sshLoading.set(false);
      },
      error: (error) => {
        this.sshError.set(error);
        this.sshLoading.set(false);
      },
    });
  }

  loadSSHHostKeys(): void {
    this.sshHostKeysLoading.set(true);
    this.gitSshHostKeysLoadError.set(null);
    requestIfProjectMember(this.resolvedProject(), () => this.projectsService.listSSHHostKeys(this.projectName)).subscribe({
      next: (keys) => {
        this.sshHostKeys.set(keys);
        this.sshHostKeysLoading.set(false);
      },
      error: (error) => {
        this.gitSshHostKeysLoadError.set(error);
        this.sshHostKeysLoading.set(false);
      },
    });
  }

  loadHTTPSGitCredentials(): void {
    this.httpsGitCredentialsLoading.set(true);
    this.httpsGitCredentialsLoadError.set(null);
    requestIfProjectMember(this.resolvedProject(), () => this.projectsService.listSavedHTTPSGitCredentials(this.projectName)).subscribe({
      next: (credentials) => {
        this.httpsGitCredentials.set(credentials);
        this.httpsGitCredentialsLoading.set(false);
      },
      error: (error) => {
        this.httpsGitCredentialsLoadError.set(error);
        this.httpsGitCredentialsLoading.set(false);
      },
    });
  }

  saveSettings(): void {
    if (this.saving() || !this.accessService.isWritable(this.access()) || this.saveBlockedReason) return;
    const saved = this.savedForm;
    const { public: visibility, git_credential_hosts, ...fields } = this.formData;
    const patch: PatchProjectRequest = Object.fromEntries(
      Object.entries(fields).filter(([key, value]) => saved[key as keyof ProjectForm] !== value),
    );
    if (git_credential_hosts !== saved.git_credential_hosts) {
      const hosts = splitLines(git_credential_hosts);
      patch.git_credential_hosts = hosts.length > 0 ? hosts : null;
    }
    const save = () => {
      this.saving.set(true);
      const requests: Observable<unknown>[] = [];
      if (Object.keys(patch).length > 0) {
        requests.push(this.projectsService.updateProject(this.projectName, patch));
      }
      if (visibility !== saved.public) {
        requests.push(visibility ? this.projectsService.setPublic(this.projectName) : this.projectsService.setPrivate(this.projectName));
      }
      return concat(...requests).pipe(toArray());
    };

    this.saveError.set(null);
    this.saveSettingsWithPrivateToPublicConfirmation({
      kind: 'project',
      target: formatEntityLabel({ display_name: this.project()?.display_name, name: this.projectName }),
      becomesPublic: visibility && !saved.public,
      save,
    })
      .pipe(finalize(() => this.saving.set(false)))
      .subscribe({
        next: () => {
          this.notify.success('Project settings saved');
          this.loadProject();
        },
        error: (error: unknown) => this.saveError.set(apiErrorMessage(error, 'Failed to save settings.')),
      });
  }

  deleteProject(): void {
    confirmDeleteWithPublishedSboms(this.confirm, 'project', {
      title: 'Delete project',
      target: formatEntityLabel({ display_name: this.project()?.display_name, name: this.projectName }),
      consequence: "The project's tasks, evaluations, builds, logs, secrets, workers and members are deleted.",
      isIrreversible: true,
      confirmLabel: 'Delete',
      failure: 'Project deletion failed.',
    }, (publishedSbomCount) => this.projectsService.deleteProject(this.projectName, publishedSbomCount)).subscribe(() => {
      this.notify.success('Project deleted');
      this.router.navigateByUrl(links.projects());
    });
  }

  regenerateSSHKey(): void {
    this.confirm
      .confirm({
        title: 'Regenerate SSH key',
        target: formatEntityLabel({ display_name: this.project()?.display_name, name: this.projectName }),
        consequence:
          "Three things stop working right away with the current key. A repository with this deploy key can lose access. The project can't decrypt secrets that are encrypted in the repository until someone can encrypt them again with the new key. Servers for remote builds reject Gradient until the new key is present in authorized_keys.",
        confirmLabel: 'Regenerate',
        failure: 'SSH key generation failed.',
        action: () => this.projectsService.generateSSHKey(this.projectName),
      })
      .subscribe((key) => this.showSSHKey(key));
  }

  generateSSHKey(): void {
    this.generatingSSH.set(true);
    this.projectsService
      .generateSSHKey(this.projectName)
      .pipe(finalize(() => this.generatingSSH.set(false)))
      .subscribe({
        next: (key) => this.showSSHKey(key),
        error: (error: unknown) => this.notify.failure('SSH key generation failed', error),
      });
  }

  scanHostConfirmFingerprintAndSave(key: GitSshHostKeyResponse): void {
    this.hostKeyIdBeingScanned.set(key.id);
    this.projectsService
      .scanSavedHostKey(this.projectName, key.id)
      .pipe(
        finalize(() => this.hostKeyIdBeingScanned.set(null)),
        switchMap((scanned) => {
          const { success, ...dialog } = getChangedHostKeyDialogText(key, scanned.fingerprint);
          return this.confirm
            .confirm({
              ...dialog,
              target: `${key.host}:${key.port}`,
              failure: 'Failed to save the host key.',
              action: () =>
                this.projectsService.saveHostKey(this.projectName, {
                  host: key.host,
                  port: key.port,
                  public_key: scanned.public_key,
                }),
            })
            .pipe(map(() => success));
        }),
      )
      .subscribe({
        next: (success) => {
          this.notify.success(success);
          this.loadSSHHostKeys();
        },
        error: (error: unknown) => this.notify.failure('Reading the host key from the Git server failed', error),
      });
  }

  confirmAndDeleteSavedHostKey(key: GitSshHostKeyResponse): void {
    this.confirm
      .confirm({
        title: 'Delete Host Key',
        target: `${key.host}:${key.port}`,
        consequence: 'The next SSH fetch from this Git server can trust the key the server presents and save it again.',
        confirmLabel: 'Delete',
        failure: 'Failed to delete host key.',
        action: () => this.projectsService.deleteSavedHostKey(this.projectName, key.id),
      })
      .subscribe(() => {
        this.notify.success('Host key deleted');
        this.loadSSHHostKeys();
      });
  }

  openHttpsCredentialDialogForNewHost(): void {
    this.fillHttpsCredentialDialogAndOpen('', '', false);
  }

  openHttpsCredentialDialogForExistingCredential(credential: GitHttpsCredentialResponse): void {
    this.fillHttpsCredentialDialogAndOpen(credential.host, credential.username, true);
  }

  saveHttpsCredentialThenCloseAndReloadList(): void {
    if (!this.canSubmitHttpsCredentialDialog()) return;
    this.isSavingHttpsCredential.set(true);
    this.httpsCredentialSaveError.set(null);
    this.projectsService
      .saveHttpsGitCredential(this.projectName, {
        host: this.httpsCredentialDialogHost().trim(),
        username: this.httpsCredentialDialogUsername().trim(),
        password: this.httpsCredentialPasswordInput(),
      })
      .pipe(finalize(() => this.isSavingHttpsCredential.set(false)))
      .subscribe({
        next: () => {
          this.closeHttpsCredentialDialogAndClearPassword();
          this.notify.success('HTTPS credential saved');
          this.loadHTTPSGitCredentials();
        },
        error: (error: unknown) => this.httpsCredentialSaveError.set(apiErrorMessage(error, 'Failed to save the HTTPS credential.')),
      });
  }

  closeHttpsCredentialDialogAndClearPassword(): void {
    this.isHttpsGitCredentialDialogOpen.set(false);
    this.httpsCredentialPasswordInput.set('');
  }

  confirmAndDeleteHttpsGitCredential(credential: GitHttpsCredentialResponse): void {
    this.confirm
      .confirm({
        title: 'Delete HTTPS credential',
        target: credential.host,
        consequence: 'Fetches of repositories from this host by Gradient now use HTTPS without credentials. Private repository fetches fail.',
        confirmLabel: 'Delete',
        failure: 'Failed to delete HTTPS credentials.',
        action: () => this.projectsService.deleteSavedHttpsGitCredential(this.projectName, credential.id),
      })
      .subscribe(() => {
        this.notify.success('HTTPS credential deleted');
        this.loadHTTPSGitCredentials();
      });
  }

  private fillHttpsCredentialDialogAndOpen(host: string, username: string, replacing: boolean): void {
    this.httpsCredentialDialogHost.set(host);
    this.httpsCredentialDialogUsername.set(username);
    this.httpsCredentialPasswordInput.set('');
    this.replacing.set(replacing);
    this.httpsCredentialSaveError.set(null);
    this.isHttpsGitCredentialDialogOpen.set(true);
  }

  private showSSHKey(key: string): void {
    this.sshKey.set(key);
    this.notify.success('SSH key generated');
  }
}
