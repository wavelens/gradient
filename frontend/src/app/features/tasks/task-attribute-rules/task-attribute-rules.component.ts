/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute } from '@angular/router';
import { Observable, forkJoin } from 'rxjs';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { CanComponentDeactivate } from '@core/guards/unsaved-changes.guard';
import { TasksService } from '@core/services/tasks.service';
import { apiErrorMessage } from '@core/services/api.service';
import { injectTaskAccessData, injectTaskAccessTo } from '@core/resolvers/inject-access';
import { AttributeRulesResponse, ConfiguredPathRule, PathChangeRule, PathRule } from '@core/models';
import {
  BadgeComponent,
  ButtonComponent,
  CheckboxComponent,
  DialogComponent,
  EmptyStateComponent,
  FormFieldComponent,
  IconComponent,
  InputDirective,
  LoadMoreComponent,
  LoadStateComponent,
  PageLayoutComponent,
  RowListComponent,
  SelectComponent,
  SettingsSectionComponent,
  TableComponent,
  TooltipDirective,
} from '@gradient/ui/ui';
import {
  AccessService,
  ManagedDisableDirective,
  ServerConfigurationManagedLockButtonComponent,
  SettingsAccessStateBadgeComponent,
  WritableDirective,
  disableFileTaskEditing,
  requestIfProjectMember,
} from '@shared/access';
import { ConfirmService } from '@shared/confirm';
import { unsavedChanges } from '@shared/forms';
import { LabelHelpComponent } from '@shared/ui';
import { RelativeTimePipe, plural } from '@shared/text';
import { WildcardPatternEditorComponent, wildcardError } from '@shared/wildcard';
import { TaskSettingsNavigationComponent } from '../task-settings-navigation/task-settings-navigation.component';

const PATHS_PER_PAGE = 100;

@Component({
  selector: 'app-task-attribute-rules',
  standalone: true,
  imports: [
    BadgeComponent,
    ButtonComponent,
    CheckboxComponent,
    DialogComponent,
    EmptyStateComponent,
    FormFieldComponent,
    FormsModule,
    IconComponent,
    InputDirective,
    LabelHelpComponent,
    LoadMoreComponent,
    LoadStateComponent,
    ManagedDisableDirective,
    PageLayoutComponent,
    RelativeTimePipe,
    RowListComponent,
    SelectComponent,
    ServerConfigurationManagedLockButtonComponent,
    SettingsAccessStateBadgeComponent,
    SettingsSectionComponent,
    TableComponent,
    TaskSettingsNavigationComponent,
    TooltipDirective,
    WildcardPatternEditorComponent,
    WritableDirective,
  ],
  templateUrl: './task-attribute-rules.component.html',
  styleUrl: './task-attribute-rules.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class TaskAttributeRulesComponent implements OnInit, CanComponentDeactivate {
  private route = inject(ActivatedRoute);
  private tasksService = inject(TasksService);
  private crumbs = inject(BreadcrumbsService);
  private notify = inject(NotifyService);
  private confirm = inject(ConfirmService);
  private accessService = inject(AccessService);
  private taskAccessData = injectTaskAccessData();
  private taskEditAccess = injectTaskAccessTo('editTask');

  protected readonly plural = plural;
  protected readonly ruleOptions: { label: string; value: PathChangeRule }[] = [
    { label: 'Learned', value: 'decide_from_learned_results' },
    { label: 'Always Build', value: 'always_build_attribute_on_path_change' },
    { label: 'Ignore', value: 'ignore_path_changes' },
  ];

  access = computed(() => ({ ...this.taskEditAccess(), managed: false }));
  skipAttributesAccess = computed(() =>
    disableFileTaskEditing(this.taskEditAccess(), !!this.taskAccessData()?.task?.source_repository),
  );
  skipForm = { patterns: '', autoLearnSkipRules: true };
  savingSkipAttributes = signal(false);
  readonly unsaved = unsavedChanges(() => this.skipForm, 'Skip Rules');

  loading = signal(true);
  loadError = signal<unknown>(null);
  saving = signal(false);
  attributes = signal<AttributeRulesResponse[]>([]);
  pathRules = signal<ConfiguredPathRule[]>([]);
  isPathRuleEditable = computed(() => this.accessService.isWritable(this.skipAttributesAccess()));
  hasSeveralBranches = computed(() => new Set(this.attributes().map((attribute) => attribute.branch)).size > 1);
  openPathTableAttributeIds = signal<ReadonlySet<string>>(new Set());
  private shownPathCounts = signal<ReadonlyMap<string, number>>(new Map());

  newRuleAttribute = signal<AttributeRulesResponse | null>(null);
  newRule: { path: string; rule: PathChangeRule } = { path: '', rule: 'always_build_attribute_on_path_change' };
  submitAttempted = signal(false);
  dialogError = signal<string | null>(null);

  projectName = '';
  taskName = '';
  breadcrumb = computed(() => this.crumbs.taskSettings(this.projectName, this.taskName));

  get newPathError(): string | null {
    const path = this.newRule.path.trim().replace(/\/+$/, '');
    if (!path) return 'Enter a path.';
    return path.split('/').some((segment) => ['', '.', '..'].includes(segment)) ? 'Enter a path relative to the repository root.' : null;
  }

  get skipPatternsError(): string | null {
    return this.skipForm.patterns ? wildcardError(this.skipForm.patterns, true) : null;
  }

  get emptyLearnedAttributesMessage(): string {
    return this.skipForm.patterns
      ? 'Attributes show up here after a build of the pull request and a later build of the target branch.'
      : 'Save a pattern above first. Matching attributes show up here after a build of a pull request and a later build of the target branch.';
  }

  canDeactivate(): boolean | Observable<boolean> {
    return this.unsaved.canLeave();
  }

  ngOnInit(): void {
    this.projectName = this.route.snapshot.paramMap.get('project') || '';
    this.taskName = this.route.snapshot.paramMap.get('task') || '';
    this.loadPatternsAndAttributes();
  }

  loadPatternsAndAttributes(): void {
    this.loading.set(true);
    this.loadError.set(null);
    requestIfProjectMember(this.taskAccessData()?.task, () =>
      forkJoin({
        task: this.tasksService.getTaskInfo(this.projectName, this.taskName),
        attributes: this.tasksService.getAttributeRules(this.projectName, this.taskName),
      }),
    ).subscribe({
      next: ({ task, attributes }) => {
        this.skipForm = { patterns: task.may_skip_attributes.join(','), autoLearnSkipRules: task.auto_learn_skip_rules };
        this.unsaved.mark();
        this.pathRules.set(task.skip_path_rules);
        this.attributes.set(attributes);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
    });
  }

  saveMaySkipAttributes(): void {
    if (this.savingSkipAttributes() || !this.unsaved.changed() || this.skipPatternsError) return;
    if (!this.accessService.isWritable(this.skipAttributesAccess())) return;
    const { patterns, autoLearnSkipRules } = this.skipForm;
    this.savingSkipAttributes.set(true);
    this.tasksService
      .updateTask(this.projectName, this.taskName, {
        may_skip_attributes: patterns ? patterns.split(',') : [],
        auto_learn_skip_rules: autoLearnSkipRules,
      })
      .subscribe({
        next: () => {
          this.savingSkipAttributes.set(false);
          this.unsaved.mark();
          this.notify.success('Task settings saved');
          this.loadAttributes();
        },
        error: (error: unknown) => {
          this.savingSkipAttributes.set(false);
          this.notify.failure('Failed to save settings.', error);
        },
      });
  }

  savePathRules(changed: ConfiguredPathRule, rule: PathChangeRule): void {
    if (this.saving() || changed.rule === rule) return;
    const rules = this.pathRules().map((current) => (current === changed ? { ...current, rule } : current));
    this.saving.set(true);
    this.tasksService.updateTask(this.projectName, this.taskName, { skip_path_rules: rules }).subscribe({
      next: () => {
        this.saving.set(false);
        this.pathRules.set(rules);
        this.notify.success('Rule saved');
        this.loadAttributes();
      },
      error: (error: unknown) => {
        this.saving.set(false);
        this.pathRules.set(this.pathRules().map((current) => ({ ...current })));
        this.notify.failure('Failed to save the rule.', error);
      },
    });
  }

  deletePathRule(deleted: ConfiguredPathRule): void {
    const rules = this.pathRules().filter((current) => current !== deleted);
    this.confirm
      .confirm({
        title: 'Delete Path Rule',
        target: deleted.path,
        consequence: 'The shared rules and learned results then decide about changes under this path.',
        confirmLabel: 'Delete',
        failure: 'Failed to delete the rule.',
        action: () => this.tasksService.updateTask(this.projectName, this.taskName, { skip_path_rules: rules }),
      })
      .subscribe(() => {
        this.pathRules.set(rules);
        this.notify.success('Rule deleted');
        this.loadAttributes();
      });
  }

  private loadAttributes(): void {
    this.tasksService.getAttributeRules(this.projectName, this.taskName).subscribe({
      next: (attributes) => this.attributes.set(attributes),
      error: (error: unknown) => this.notify.failure('Failed to load the skip rules.', error),
    });
  }

  togglePathTable(id: string): void {
    const open = new Set(this.openPathTableAttributeIds());
    if (!open.delete(id)) open.add(id);
    this.openPathTableAttributeIds.set(open);
  }

  shownPaths(attribute: AttributeRulesResponse): PathRule[] {
    return attribute.paths.slice(0, this.shownPathCounts().get(attribute.id) ?? PATHS_PER_PAGE);
  }

  showMorePaths(attribute: AttributeRulesResponse): void {
    const shown = this.shownPaths(attribute).length + PATHS_PER_PAGE;
    this.shownPathCounts.set(new Map(this.shownPathCounts()).set(attribute.id, shown));
  }

  pathBuildProgressText(path: PathRule): string {
    if (path.count_children_separately) return 'Counted per subpath';
    if (path.successful_builds_before_skip == null) return 'Always builds';
    return `${path.successful_changes_since_failure} of ${path.successful_builds_before_skip}`;
  }

  openNewRuleDialog(attribute: AttributeRulesResponse): void {
    this.newRule = { path: '', rule: 'always_build_attribute_on_path_change' };
    this.submitAttempted.set(false);
    this.dialogError.set(null);
    this.newRuleAttribute.set(attribute);
  }

  saveNewRule(): void {
    const attribute = this.newRuleAttribute();
    this.submitAttempted.set(true);
    if (!attribute || this.newPathError) return;
    this.dialogError.set(null);
    this.savePathRule(attribute, this.newRule.path.trim(), this.newRule.rule, (error) =>
      this.dialogError.set(apiErrorMessage(error, 'Failed to save the rule.')),
    );
  }

  savePathRule(
    attribute: AttributeRulesResponse,
    path: string,
    rule: PathChangeRule,
    showError = (error: unknown) => this.notify.failure('Failed to save the rule.', error),
  ): void {
    if (this.saving()) return;
    this.saving.set(true);
    this.tasksService
      .setAttributeRule(this.projectName, this.taskName, { attribute_build_learning: attribute.id, path, rule })
      .subscribe({
        next: () => {
          this.saving.set(false);
          this.newRuleAttribute.set(null);
          this.notify.success('Rule saved');
          this.loadAttributes();
        },
        error: (error: unknown) => {
          this.saving.set(false);
          showError(error);
          this.loadAttributes();
        },
      });
  }
}
