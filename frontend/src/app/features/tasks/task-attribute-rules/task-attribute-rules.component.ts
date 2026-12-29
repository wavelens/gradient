/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { ActivatedRoute } from '@angular/router';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { TasksService } from '@core/services/tasks.service';
import { apiErrorMessage } from '@core/services/api.service';
import { injectTaskAccessData, injectTaskAccessTo } from '@core/resolvers/inject-access';
import { AttributeRulesResponse, PathChangeRule, PathRule } from '@core/models';
import {
  BadgeComponent,
  ButtonComponent,
  DialogComponent,
  FormFieldComponent,
  IconComponent,
  InputDirective,
  LoadMoreComponent,
  LoadStateComponent,
  PageLayoutComponent,
  RowListComponent,
  SelectComponent,
  TableComponent,
  TooltipDirective,
} from '@gradient/ui/ui';
import { SettingsAccessStateBadgeComponent, WritableDirective, requestIfProjectMember } from '@shared/access';
import { LabelHelpComponent } from '@shared/ui';
import { RelativeTimePipe, plural } from '@shared/text';
import { TaskSettingsNavigationComponent } from '../task-settings-navigation/task-settings-navigation.component';

const PATHS_PER_PAGE = 100;

@Component({
  selector: 'app-task-attribute-rules',
  standalone: true,
  imports: [
    BadgeComponent,
    ButtonComponent,
    DialogComponent,
    FormFieldComponent,
    FormsModule,
    IconComponent,
    InputDirective,
    LabelHelpComponent,
    LoadMoreComponent,
    LoadStateComponent,
    PageLayoutComponent,
    RelativeTimePipe,
    RowListComponent,
    SelectComponent,
    SettingsAccessStateBadgeComponent,
    TableComponent,
    TaskSettingsNavigationComponent,
    TooltipDirective,
    WritableDirective,
  ],
  templateUrl: './task-attribute-rules.component.html',
  styleUrl: './task-attribute-rules.component.scss',
  changeDetection: ChangeDetectionStrategy.Eager,
})
export class TaskAttributeRulesComponent implements OnInit {
  private route = inject(ActivatedRoute);
  private tasksService = inject(TasksService);
  private crumbs = inject(BreadcrumbsService);
  private notify = inject(NotifyService);
  private taskAccessData = injectTaskAccessData();
  private taskEditAccess = injectTaskAccessTo('editTask');

  protected readonly plural = plural;
  protected readonly ruleOptions: { label: string; value: PathChangeRule }[] = [
    { label: 'Learned', value: 'decide_from_learned_results' },
    { label: 'Always Build', value: 'always_build_attribute_on_path_change' },
    { label: 'Ignore', value: 'ignore_path_changes' },
  ];

  access = computed(() => ({ ...this.taskEditAccess(), managed: false }));
  loading = signal(true);
  loadError = signal<unknown>(null);
  saving = signal(false);
  attributes = signal<AttributeRulesResponse[]>([]);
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

  ngOnInit(): void {
    this.projectName = this.route.snapshot.paramMap.get('project') || '';
    this.taskName = this.route.snapshot.paramMap.get('task') || '';
    this.loadAttributes();
  }

  loadAttributes(): void {
    this.loadError.set(null);
    requestIfProjectMember(this.taskAccessData()?.task, () =>
      this.tasksService.getAttributeRules(this.projectName, this.taskName),
    ).subscribe({
      next: (attributes) => {
        this.attributes.set(attributes);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.loadError.set(error);
        this.loading.set(false);
      },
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
