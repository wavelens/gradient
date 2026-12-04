/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute, RouterLink } from '@angular/router';
import { Observable } from 'rxjs';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { injectProject } from '@core/resolvers/project-access.resolver';
import { ProjectNixChannelService } from '@core/services/project-nix-channel.service';
import { NotifyService } from '@core/services/notify.service';
import { apiErrorMessage } from '@core/services/api.service';
import { accessTo, ProjectNixChannelSummary } from '@core/models';
import {
  ButtonComponent,
  DialogComponent,
  FormFieldComponent,
  InputDirective,
  LoadStateComponent,
  MessageBannerComponent,
  PageLayoutComponent,
  RowComponent,
  RowListComponent,
} from '@gradient/ui/ui';
import { AccessService, ServerConfigurationManagedLockButtonComponent, requestIfProjectMember } from '@shared/access';
import { ConfirmService } from '@shared/confirm';
import { links } from '@shared/routing';
import { ProjectSettingsNavigationComponent } from '../project-settings-navigation/project-settings-navigation.component';

const CHANNEL_NAME = /^[A-Za-z_][A-Za-z0-9_-]*$/;

@Component({
  selector: 'app-project-nix-channels',
  standalone: true,
  imports: [
    ProjectSettingsNavigationComponent,
    FormsModule,
    RouterLink,
    ButtonComponent,
    DialogComponent,
    FormFieldComponent,
    InputDirective,
    LoadStateComponent,
    MessageBannerComponent,
    PageLayoutComponent,
    RowComponent,
    RowListComponent,
    ServerConfigurationManagedLockButtonComponent,
  ],
  templateUrl: './nix-channels.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './nix-channels.component.scss',
})
export class NixChannelsComponent implements OnInit {
  private route = inject(ActivatedRoute);
  private channelService = inject(ProjectNixChannelService);
  private resolvedProject = injectProject();
  private crumbs = inject(BreadcrumbsService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private accessService = inject(AccessService);

  access = computed(() => accessTo(this.resolvedProject(), 'manageProjectSettings'));
  nixChannelsEnabled = computed(() => this.resolvedProject()?.enable_nix_channels ?? false);
  canManageChannels = computed(() => this.nixChannelsEnabled() && this.accessService.isWritable(this.access()));
  loading = signal(true);
  loadError = signal<unknown>(null);
  channels = signal<ProjectNixChannelSummary[]>([]);

  dialogOpen = signal(false);
  channelToEdit = signal<ProjectNixChannelSummary | null>(null);
  name = signal('');
  url = signal('');
  saving = signal(false);
  formError = signal<string | null>(null);

  projectName = '';
  breadcrumb = computed(() => this.crumbs.projectSettings(this.projectName));
  generalSettingsLink = computed(() => links.projectPage(this.projectName, 'settings'));
  nameError = computed(() => {
    const name = this.name();
    if (name === '' || this.channelToEdit()) return null;
    if (!CHANNEL_NAME.test(name)) return 'Start the name with a letter or an underscore. Letters, digits, underscores and dashes can follow.';
    return name === 'self' ? 'Nix flakes reserve the name self.' : null;
  });
  canSave = computed(() => this.name() !== '' && this.nameError() === null && this.url().trim() !== '' && !this.saving());

  ngOnInit(): void {
    this.projectName = this.route.snapshot.paramMap.get('project') || '';
    this.loadChannels();
  }

  loadChannels(): void {
    this.loading.set(true);
    this.loadError.set(null);
    requestIfProjectMember(this.resolvedProject(), () => this.channelService.list(this.projectName)).subscribe({
      next: (channels) => {
        this.channels.set(channels);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  startAdd(): void {
    this.openDialog(null);
  }

  openChannelUrlDialog(channel: ProjectNixChannelSummary): void {
    this.openDialog(channel);
  }

  save(): void {
    if (!this.canSave()) return;
    const channel = this.channelToEdit();
    const url = this.url().trim();
    const request: Observable<ProjectNixChannelSummary> = channel
      ? this.channelService.updateChannelUrlByName(this.projectName, channel.name, url)
      : this.channelService.create(this.projectName, this.name(), url);
    this.saving.set(true);
    this.formError.set(null);
    request.subscribe({
      next: () => {
        this.saving.set(false);
        this.closeDialog();
        this.notify.success('Nix channel saved');
        this.loadChannels();
      },
      error: (error: unknown) => {
        this.formError.set(apiErrorMessage(error, 'Failed to save the Nix channel.'));
        this.saving.set(false);
      },
    });
  }

  closeDialog(): void {
    this.dialogOpen.set(false);
  }

  startDelete(channel: ProjectNixChannelSummary): void {
    this.confirm
      .confirm({
        title: 'Delete Nix channel',
        target: channel.name,
        consequence: 'Evaluations of this project no longer find this channel.',
        confirmLabel: 'Delete',
        failure: 'Failed to delete the Nix channel.',
        action: () => this.channelService.remove(this.projectName, channel.name),
      })
      .subscribe(() => {
        this.notify.success('Nix channel deleted');
        this.loadChannels();
      });
  }

  private openDialog(channel: ProjectNixChannelSummary | null): void {
    this.channelToEdit.set(channel);
    this.name.set(channel?.name ?? '');
    this.url.set(channel?.url ?? '');
    this.formError.set(null);
    this.dialogOpen.set(true);
  }
}
