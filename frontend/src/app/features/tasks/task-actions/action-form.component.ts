/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, ElementRef, OnChanges, SimpleChanges, computed, inject, input, output, signal, viewChild, ChangeDetectionStrategy } from '@angular/core';
import { CommonModule } from '@angular/common';
import { FormsModule } from '@angular/forms';
import { RouterLink } from '@angular/router';
import { ConfigService } from '@core/services/config.service';
import {
  ACTION_TYPE_LABEL,
  ActionType,
  ActionResponse,
  CreateActionRequest,
  UpdateActionRequest,
  PatchGeneratorKind,
  PrGranularity,
  VerifyGate,
  ActionConfig,
  GitHostConnectionSummary,
} from '@core/models';
import { ActionEventsComponent } from './action-events.component';
import {
  ButtonComponent,
  CheckboxComponent,
  DialogComponent,
  FormFieldComponent,
  InputDirective,
  SelectComponent,
} from '@gradient/ui/ui';
import { LabelHelpComponent, entityToPickerOption, type DisplayNameAndName } from '@shared/ui';
import { fieldChecks, getUrlOriginOrRawText, injectRevealFirstInvalid } from '@shared/forms';
import { links } from '@shared/routing';

type FormMode = 'create' | 'edit';

interface TaskOption extends DisplayNameAndName {
  id: string;
}

const DEFAULT_BRANCH_PATTERN: Record<PatchGeneratorKind, string> = {
  flake_lock: 'gradient/flake-lock-update',
  exec_tree: 'gradient/{entry_point}',
};

const EMAIL = /^[^\s@]+@[^\s@]+$/;
const TEAM_RECIPIENT = /^team:\S+$/;
const MATRIX_ROOM_ID = /^![^\s:]+(?::\S+)?$/;

type ActionField =
  | 'name'
  | 'recipients'
  | 'url'
  | 'homeserver'
  | 'roomId'
  | 'matrixToken'
  | 'slackUrl'
  | 'gitHostConnection'
  | 'branchPattern'
  | 'startTask'
  | 'events';

const FIELDS_OF_TYPE: Record<ActionType, ActionField[]> = {
  send_mail: ['name', 'recipients', 'events'],
  send_web_request: ['name', 'url', 'events'],
  send_matrix_message: ['name', 'homeserver', 'roomId', 'matrixToken', 'events'],
  send_slack_message: ['name', 'slackUrl', 'events'],
  open_pr: ['name', 'gitHostConnection', 'branchPattern'],
  start_evaluation: ['name', 'startTask', 'events'],
};

const required = (value: string, message: string): string | null => (value.trim() ? null : message);
const requiredUrl = (value: string, message: string): string | null =>
  required(value, message) ?? fieldChecks.httpUrl(value);

@Component({
  selector: 'app-action-form',
  standalone: true,
  imports: [
    RouterLink,
    LabelHelpComponent,
    CommonModule,
    FormsModule,
    DialogComponent,
    ButtonComponent,
    InputDirective,
    SelectComponent,
    CheckboxComponent,
    InputDirective,
    ActionEventsComponent,
    FormFieldComponent,
  ],
  templateUrl: './action-form.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './action-form.component.scss',
})
export class ActionFormComponent implements OnChanges {
  protected readonly links = links;
  private config = inject(ConfigService);
  private actionForm = viewChild<ElementRef<HTMLElement>>('actionForm');
  private revealFirstInvalid = injectRevealFirstInvalid();

  mode = input<FormMode>('create');
  existing = input<ActionResponse | null>(null);
  projectGitHostConnections = input<GitHostConnectionSummary[] | null>(null);
  tasks = input<TaskOption[]>([]);
  open = input<boolean>(false);
  error = input<string | null>(null);
  busy = input(false);

  saved = output<CreateActionRequest | UpdateActionRequest>();
  closed = output<void>();

  visible = signal(false);
  type = signal<ActionType>('send_mail');
  name = signal('');
  active = signal(true);
  events = signal<string[]>([]);
  readonly taskFamilies = ['build', 'evaluation', 'exec_job', 'task'];
  recipientsRaw = signal('');
  teams = input<string[]>([]);
  project = input<string>('');
  task = input<string>('');
  canGrantTeams = input(false);
  teamOptions = computed(() => this.teams().map((team) => ({ label: team, value: team })));

  addTeamRecipient(team: string | null): void {
    if (!team) return;
    const current = this.recipientsRaw().trim();
    const entry = `team:${team}`;
    this.recipientsRaw.set(current ? `${current}, ${entry}` : entry);
  }
  subjectTemplate = signal('');
  url = signal('');
  tokenValue = signal('');
  homeserver = signal('');
  initialHomeserverUrl = signal('');
  accessTokenRequiredBecauseHomeserverUrlChanged = computed(
    () =>
      this.mode() === 'edit' &&
      !!this.initialHomeserverUrl() &&
      getUrlOriginOrRawText(this.homeserver().trim()) !== getUrlOriginOrRawText(this.initialHomeserverUrl()),
  );
  roomId = signal('');
  secretValue = signal('');
  gitHostConnectionId = signal('');
  prGenerator = signal<PatchGeneratorKind>('flake_lock');
  prGranularity = signal<PrGranularity>('per_run');
  prVerifyGate = signal<VerifyGate>('build');
  prBranchPattern = signal(DEFAULT_BRANCH_PATTERN.flake_lock);
  prTitleTemplate = signal('');
  prBodyTemplate = signal('');
  prUpdateExisting = signal(true);
  startTask = signal('');

  readonly generatorOptions: { label: string; value: PatchGeneratorKind }[] = [
    { label: 'Flake Lock', value: 'flake_lock' },
    { label: 'Exec Tree', value: 'exec_tree' },
  ];

  readonly granularityOptions: { label: string; value: PrGranularity }[] = [
    { label: 'Per Run', value: 'per_run' },
    { label: 'Per Input', value: 'per_input' },
  ];

  readonly verifyGateOptions: { label: string; value: VerifyGate }[] = [
    { label: 'None', value: 'none' },
    { label: 'Eval', value: 'eval' },
    { label: 'Build', value: 'build' },
  ];

  readonly smtpEnabled = computed(() => this.config.smtpEnabled);

  readonly typeOptions = computed(() =>
    (
      [
        'send_mail',
        'send_web_request',
        'send_matrix_message',
        'send_slack_message',
        'open_pr',
        'start_evaluation',
      ] as ActionType[]
    )
      .filter((value) => value !== 'send_mail' || this.smtpEnabled())
      .map((value) => ({ label: ACTION_TYPE_LABEL[value], value })),
  );

  readonly taskOptions = computed(() => this.tasks().map((t) => entityToPickerOption(t, t.id)));

  readonly gitHostConnectionDropdownOptions = computed(() =>
    (this.projectGitHostConnections() ?? [])
      .filter((connection) => connection.reports_status)
      .map((connection) => ({ label: connection.display_name, value: connection.id })),
  );

  private readonly connectionsWithReportsOff = computed(() =>
    (this.projectGitHostConnections() ?? []).filter((connection) => !connection.reports_status),
  );
  readonly projectGitConnectionsWithReportsOff = computed(() =>
    this.connectionsWithReportsOff().filter((connection) => connection.owner.type === 'project'),
  );
  readonly teamOrInstanceConnectionsWithReportsOff = computed(() =>
    this.connectionsWithReportsOff().filter((connection) => connection.owner.type !== 'project'),
  );

  readonly defaultBranchPattern = computed(() => DEFAULT_BRANCH_PATTERN[this.prGenerator()]);

  readonly prEventsHint = computed(() =>
    this.prGenerator() === 'exec_tree'
      ? 'Fires when an exec job of this task completes with a changed tree.'
      : 'A PR action fires automatically when an input_update evaluation passes its verify gate. No event triggers apply.',
  );

  readonly typeRadioDisabled = computed(() => this.mode() === 'edit');

  readonly submitAttempted = signal(false);
  private readonly touched = signal<ReadonlySet<ActionField>>(new Set());

  readonly errors = computed<Record<ActionField, string | null>>(() => {
    const creating = this.mode() === 'create';
    return {
      name: required(this.name(), 'Enter a name for the action.'),
      recipients: this.recipientsError(),
      url: requiredUrl(this.url(), 'Enter a URL.'),
      homeserver: requiredUrl(this.homeserver(), 'Enter the homeserver URL.'),
      roomId:
        required(this.roomId(), 'Enter the room ID.') ??
        (MATRIX_ROOM_ID.test(this.roomId().trim())
          ? null
          : 'Start the room ID with ! and use no spaces (for example !abc:example.org).'),
      matrixToken: creating || this.accessTokenRequiredBecauseHomeserverUrlChanged() ? required(this.secretValue(), 'Enter the access token.') : null,
      slackUrl: creating
        ? requiredUrl(this.secretValue(), 'Enter the webhook URL.')
        : fieldChecks.httpUrl(this.secretValue()),
      gitHostConnection: this.gitHostConnectionId() ? null : 'Select a connection to a Git host.',
      branchPattern: this.branchPatternError(),
      startTask: this.startTask() ? null : 'Select a task.',
      events: this.events().length ? null : 'Select at least one event.',
    };
  });

  readonly hasErrors = computed(() => FIELDS_OF_TYPE[this.type()].some((field) => this.errors()[field]));

  showError(field: ActionField): boolean {
    return (this.submitAttempted() || this.touched().has(field)) && !!this.errors()[field];
  }

  touch(field: ActionField, value: string | readonly unknown[]): void {
    if (value.length === 0 && !this.touched().has(field)) return;
    this.touched.update((fields) => new Set(fields).add(field));
  }

  private recipientsError(): string | null {
    const recipients = this.recipientsRaw()
      .split(',')
      .map((s) => s.trim())
      .filter((s) => s.length > 0);
    if (recipients.length === 0) return 'Enter at least one recipient.';
    const invalid = recipients.filter((r) => !EMAIL.test(r) && !TEAM_RECIPIENT.test(r));
    return invalid.length > 0 ? 'Not an email address or team:<name> entry: ' + invalid.join(', ') : null;
  }

  private branchPatternError(): string | null {
    const pattern = this.prBranchPattern().trim();
    if (!pattern) return 'Enter a branch pattern.';
    const perInput = this.prGenerator() === 'flake_lock' && this.prGranularity() === 'per_input';
    return perInput && !pattern.includes('{input}')
      ? 'Add a {input} placeholder to the branch pattern for Per Input granularity.'
      : null;
  }

  ngOnChanges(changes: SimpleChanges): void {
    if (changes['open']) this.visible.set(this.open());
    if ((changes['open'] && this.open()) || changes['existing'] || changes['mode']) this.resetFromInputs();
  }

  private resetFromInputs(): void {
    this.submitAttempted.set(false);
    this.touched.set(new Set());
    const cur = this.existing();
    if (this.mode() === 'edit' && cur) {
      this.name.set(cur.name);
      this.active.set(cur.active);
      const config = cur.config as ActionConfig;
      this.type.set(config.type);
      this.events.set([...cur.events]);
      this.applyConfigToForm(config);
      this.tokenValue.set('');
      this.secretValue.set('');
    } else {
      this.name.set('');
      this.active.set(true);
      this.type.set(this.smtpEnabled() ? 'send_mail' : 'send_web_request');
      this.events.set([]);
      this.resetConfigFields();
    }
  }

  private resetConfigFields(): void {
    this.recipientsRaw.set('');
    this.subjectTemplate.set('');
    this.url.set('');
    this.tokenValue.set('');
    this.homeserver.set('');
    this.initialHomeserverUrl.set('');
    this.roomId.set('');
    this.secretValue.set('');
    this.gitHostConnectionId.set('');
    this.startTask.set('');
    this.resetPrFields();
  }

  private resetPrFields(): void {
    this.prGenerator.set('flake_lock');
    this.prGranularity.set('per_run');
    this.prVerifyGate.set('build');
    this.prBranchPattern.set(DEFAULT_BRANCH_PATTERN.flake_lock);
    this.prTitleTemplate.set('');
    this.prBodyTemplate.set('');
    this.prUpdateExisting.set(true);
  }

  private applyConfigToForm(cfg: ActionConfig): void {
    switch (cfg.type) {
      case 'send_mail':
        this.recipientsRaw.set(cfg.recipients.join(', '));
        this.subjectTemplate.set(cfg.subject_template ?? '');
        break;
      case 'send_web_request':
        this.url.set(cfg.url);
        break;
      case 'open_pr':
        this.gitHostConnectionId.set(cfg.git_host_connection_id);
        this.resetPrFields();
        this.prGenerator.set(cfg.generator ?? this.prGenerator());
        this.prGranularity.set(cfg.granularity ?? this.prGranularity());
        this.prVerifyGate.set(cfg.verify_gate ?? this.prVerifyGate());
        this.prBranchPattern.set(cfg.branch_pattern ?? this.prBranchPattern());
        this.prTitleTemplate.set(cfg.title_template ?? '');
        this.prBodyTemplate.set(cfg.body_template ?? '');
        this.prUpdateExisting.set(cfg.update_existing ?? this.prUpdateExisting());
        break;
      case 'send_matrix_message':
        this.homeserver.set(cfg.homeserver);
        this.initialHomeserverUrl.set(cfg.homeserver);
        this.roomId.set(cfg.room_id);
        break;
      case 'send_slack_message':
        break;
      case 'start_evaluation':
        this.startTask.set(cfg.task);
        break;
    }
  }

  onTypeChange(newType: ActionType): void {
    this.type.set(newType);
    this.submitAttempted.set(false);
    this.touched.set(new Set());
    this.resetConfigFields();
  }

  onGeneratorChange(generator: PatchGeneratorKind): void {
    if (this.prBranchPattern() === DEFAULT_BRANCH_PATTERN[this.prGenerator()]) {
      this.prBranchPattern.set(DEFAULT_BRANCH_PATTERN[generator]);
    }
    this.prGenerator.set(generator);
  }

  generateToken(): void {
    const bytes = new Uint8Array(32);
    crypto.getRandomValues(bytes);
    const b64 = btoa(String.fromCharCode(...bytes))
      .replace(/\+/g, '-')
      .replace(/\//g, '_')
      .replace(/=+$/, '');
    this.tokenValue.set('gat_' + b64);
  }

  private buildConfig(): ActionConfig {
    switch (this.type()) {
      case 'send_mail': {
        const recipients = this.recipientsRaw()
          .split(',')
          .map((s) => s.trim())
          .filter((s) => s.length > 0);
        const subject = this.subjectTemplate().trim();
        const cfg: Extract<ActionConfig, { type: 'send_mail' }> = { type: 'send_mail', recipients };
        if (subject) cfg.subject_template = subject;
        return cfg;
      }
      case 'send_web_request': {
        const cfg: Extract<ActionConfig, { type: 'send_web_request' }> = {
          type: 'send_web_request',
          url: this.url().trim(),
        };
        const token = this.tokenValue().trim();
        if (token) cfg.token = token;
        return cfg;
      }
      case 'open_pr': {
        const cfg: Extract<ActionConfig, { type: 'open_pr' }> = {
          type: 'open_pr',
          git_host_connection_id: this.gitHostConnectionId(),
          generator: this.prGenerator(),
          branch_pattern: this.prBranchPattern().trim(),
          update_existing: this.prUpdateExisting(),
        };
        if (this.prGenerator() === 'flake_lock') {
          cfg.granularity = this.prGranularity();
          cfg.verify_gate = this.prVerifyGate();
        }
        const title = this.prTitleTemplate().trim();
        const body = this.prBodyTemplate().trim();
        if (title) cfg.title_template = title;
        if (body) cfg.body_template = body;
        return cfg;
      }
      case 'send_matrix_message': {
        const cfg: Extract<ActionConfig, { type: 'send_matrix_message' }> = {
          type: 'send_matrix_message',
          homeserver: this.homeserver().trim(),
          room_id: this.roomId().trim(),
        };
        const secret = this.secretValue().trim();
        if (secret) cfg.access_token = secret;
        return cfg;
      }
      case 'send_slack_message': {
        const cfg: Extract<ActionConfig, { type: 'send_slack_message' }> = { type: 'send_slack_message' };
        const secret = this.secretValue().trim();
        if (secret) cfg.webhook_url = secret;
        return cfg;
      }
      case 'start_evaluation':
        return { type: 'start_evaluation', task: this.startTask() };
    }
  }

  onSubmit(): void {
    if (this.busy()) return;
    this.submitAttempted.set(true);
    if (this.hasErrors()) {
      this.revealFirstInvalid(() => this.actionForm()?.nativeElement);
      return;
    }
    const config = this.buildConfig();
    const events = this.type() === 'open_pr' ? [] : this.events();
    if (this.mode() === 'create') {
      const req: CreateActionRequest = {
        name: this.name().trim(),
        config,
        events,
        active: this.active(),
      };
      this.saved.emit(req);
    } else {
      const req: UpdateActionRequest = {
        name: this.name().trim(),
        config,
        events,
        active: this.active(),
      };
      this.saved.emit(req);
    }
  }

  onCancel(): void {
    this.visible.set(false);
    this.closed.emit();
  }

  onVisibleChange(v: boolean): void {
    this.visible.set(v);
    if (!v) this.closed.emit();
  }
}
