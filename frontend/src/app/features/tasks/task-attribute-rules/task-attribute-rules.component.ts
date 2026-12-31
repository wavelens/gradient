/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, OnInit, computed, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { SlicePipe } from '@angular/common';
import { ActivatedRoute } from '@angular/router';
import { Observable, forkJoin, map, of, switchMap } from 'rxjs';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { CanComponentDeactivate } from '@core/guards/unsaved-changes.guard';
import { TasksService } from '@core/services/tasks.service';
import { apiErrorMessage } from '@core/services/api.service';
import { injectTaskAccessData, injectTaskAccessTo } from '@core/resolvers/inject-access';
import { AttributeRulesResponse, ConfiguredPathRule, PatchTaskRequest, PathChangeRule, PathRule, TaskResponse } from '@core/models';
import {
  BadgeComponent,
  ButtonComponent,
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
const ATTRIBUTES_PER_PAGE = 25;

interface AttributeRuleCard {
  attributes: string[];
  rules: ConfiguredPathRule[];
}

const pathRuleKey = ({ attributes, path }: ConfiguredPathRule): string => `${attributes.join(',')} ${path}`;

function replacePathRule(rules: ConfiguredPathRule[], changed: ConfiguredPathRule): ConfiguredPathRule[] | null {
  const replaced = rules.map(pathRuleKey).lastIndexOf(pathRuleKey(changed));
  return replaced < 0 ? null : rules.map((rule, index) => (index === replaced ? changed : rule));
}

function replaceOrAppendPathRule(rules: ConfiguredPathRule[], saved: ConfiguredPathRule): ConfiguredPathRule[] {
  const replaced = replacePathRule(rules, saved);
  if (replaced) return replaced;
  const afterWildcard = rules.map(({ attributes }) => attributes.join(',')).lastIndexOf(saved.attributes.join(',')) + 1 || rules.length;
  return [...rules.slice(0, afterWildcard), saved, ...rules.slice(afterWildcard)];
}

function mergeWildcardsWithServer(loaded: string[], edited: string[], current: string[]): string[] {
  return [
    ...edited.filter((wildcard) => !loaded.includes(wildcard) || current.includes(wildcard)),
    ...current.filter((wildcard) => !loaded.includes(wildcard) && !edited.includes(wildcard)),
  ];
}

@Component({
  selector: 'app-task-attribute-rules',
  standalone: true,
  imports: [
    BadgeComponent,
    ButtonComponent,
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
    SlicePipe,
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
  skipForm = { patterns: '' };
  private loadedAutoLearnWildcards: string[] = [];
  savingSkipAttributes = signal(false);
  readonly unsaved = unsavedChanges(() => this.skipForm, 'Skip Rules');

  loading = signal(true);
  loadError = signal<unknown>(null);
  saving = signal(false);
  attributes = signal<AttributeRulesResponse[]>([]);
  pathRules = signal<ConfiguredPathRule[]>([]);
  isPathRuleEditable = computed(() => this.accessService.isWritable(this.skipAttributesAccess()));
  hasSeveralBranches = computed(() => new Set(this.attributes().map((attribute) => attribute.branch)).size > 1);
  protected readonly attributesPerPage = ATTRIBUTES_PER_PAGE;
  attributeSearchText = signal('');
  shownAttributeLimit = signal(ATTRIBUTES_PER_PAGE);
  matchingPathRulesByWildcard = computed(() => {
    const cards = new Map<string, AttributeRuleCard>();
    for (const rule of this.pathRules()) {
      const key = this.joinWildcardPatterns(rule.attributes);
      const card = cards.get(key) ?? { attributes: rule.attributes, rules: [] };
      card.rules.push(rule);
      cards.set(key, card);
    }
    return [...cards.values()].filter((card) => this.matchesSearchText(card.attributes.join(', ')));
  });
  sortedMatchingAttributes = computed(() =>
    this.attributes()
      .filter((attribute) => this.matchesSearchText(`${attribute.attribute} ${attribute.branch}`))
      .sort((left, right) => Number(right.latest_is_failure) - Number(left.latest_is_failure)),
  );
  rulesOrErrorByAttributeId = signal<ReadonlyMap<string, { rules: PathRule[] | null; error: unknown }>>(new Map());
  openPathTableKeys = signal<ReadonlySet<string>>(new Set());
  private shownPathCounts = signal<ReadonlyMap<string, number>>(new Map());

  newPathRuleTarget = signal<AttributeRulesResponse | AttributeRuleCard | null>(null);
  newRule: { attributes: string; path: string; rule: PathChangeRule } = { attributes: '', path: '', rule: 'ignore_path_changes' };
  submitAttempted = signal(false);
  dialogError = signal<string | null>(null);

  projectName = '';
  taskName = '';
  breadcrumb = computed(() => this.crumbs.taskSettings(this.projectName, this.taskName));

  private get normalizedNewRulePath(): string {
    return this.newRule.path.trim().replace(/\/+$/, '');
  }

  get newWildcardError(): string | null {
    const { attributes } = this.newRule;
    if (attributes && attributes.split(',').every((pattern) => pattern.startsWith('!'))) return 'Add an Include pattern.';
    return wildcardError(attributes, true);
  }

  get newPathError(): string | null {
    const path = this.normalizedNewRulePath;
    if (!path) return 'Enter a path.';
    return path.split('/').some((segment) => ['', '.', '..'].includes(segment)) ? 'Enter a path relative to the repository root.' : null;
  }

  get skipPatternsError(): string | null {
    return this.skipForm.patterns ? wildcardError(this.skipForm.patterns, true) : null;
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
        this.setAutoLearnWildcards(task.auto_learn_wildcards);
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

  private setAutoLearnWildcards(wildcards: string[]): void {
    this.loadedAutoLearnWildcards = wildcards;
    this.skipForm = { patterns: wildcards.join(',') };
    this.unsaved.mark();
  }

  private updateTaskRules<T extends PatchTaskRequest | null>(change: (task: TaskResponse) => T): Observable<T> {
    return this.tasksService.getTaskInfo(this.projectName, this.taskName).pipe(
      map(change),
      switchMap((changed) => {
        const update: Observable<unknown> = changed ? this.tasksService.updateTask(this.projectName, this.taskName, changed) : of(null);
        return update.pipe(map(() => changed));
      }),
    );
  }

  saveAutoLearnWildcards(): void {
    if (this.savingSkipAttributes() || !this.unsaved.changed() || this.skipPatternsError) return;
    if (!this.accessService.isWritable(this.skipAttributesAccess())) return;
    const { patterns } = this.skipForm;
    const edited = patterns ? patterns.split(',') : [];
    this.savingSkipAttributes.set(true);
    this.updateTaskRules((task) => ({
      auto_learn_wildcards: mergeWildcardsWithServer(this.loadedAutoLearnWildcards, edited, task.auto_learn_wildcards),
    })).subscribe({
      next: ({ auto_learn_wildcards }) => {
        this.savingSkipAttributes.set(false);
        this.setAutoLearnWildcards(auto_learn_wildcards);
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
    this.saving.set(true);
    this.updateTaskRules((task) => {
      this.pathRules.set(task.skip_path_rules);
      const skip_path_rules = replacePathRule(task.skip_path_rules, { ...changed, rule });
      return skip_path_rules && { skip_path_rules };
    }).subscribe({
      next: (saved) => {
        this.saving.set(false);
        if (saved) {
          this.pathRules.set(saved.skip_path_rules);
          this.notify.success('Rule saved');
        } else {
          this.notify.failure('Someone deleted this rule after the page opened. Nothing saved.', null);
        }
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
    const deletedKey = pathRuleKey(deleted);
    this.confirm
      .confirm({
        title: 'Delete Path Rule',
        target: deleted.path,
        consequence: 'Learned results then decide about changes under this path, if Gradient learned any.',
        confirmLabel: 'Delete',
        failure: 'Failed to delete the rule.',
        action: () =>
          this.updateTaskRules((task) => ({ skip_path_rules: task.skip_path_rules.filter((rule) => pathRuleKey(rule) !== deletedKey) })),
      })
      .subscribe(({ skip_path_rules }) => {
        this.pathRules.set(skip_path_rules);
        this.notify.success('Rule deleted');
        this.loadAttributes();
      });
  }

  private loadAttributes(): void {
    this.tasksService.getAttributeRules(this.projectName, this.taskName).subscribe({
      next: (attributes) => {
        this.attributes.set(attributes);
        const open = attributes.map(({ id }) => id).filter((id) => this.openPathTableKeys().has(id));
        const rules = this.rulesOrErrorByAttributeId();
        this.rulesOrErrorByAttributeId.set(new Map([...rules].filter(([id]) => open.includes(id))));
        open.forEach((id) => this.loadAttributeRules(id));
      },
      error: (error: unknown) => this.notify.failure('Failed to load the skip rules.', error),
    });
  }

  loadAttributeRules(id: string): void {
    const store = (rules: PathRule[] | null, error: unknown = null) =>
      this.rulesOrErrorByAttributeId.set(new Map(this.rulesOrErrorByAttributeId()).set(id, { rules, error }));
    store(this.rulesOrErrorByAttributeId().get(id)?.rules ?? null);
    this.tasksService.getAttributeRule(this.projectName, this.taskName, id).subscribe({
      next: (rules) => store(rules),
      error: (error: unknown) => store(null, error),
    });
  }

  private matchesSearchText(text: string): boolean {
    return text.toLowerCase().includes(this.attributeSearchText().trim().toLowerCase());
  }

  setSearchText(text: string): void {
    this.attributeSearchText.set(text);
    this.shownAttributeLimit.set(ATTRIBUTES_PER_PAGE);
  }

  joinWildcardPatterns(attributes: string[]): string {
    return attributes.join(',');
  }

  togglePathTable(key: string): void {
    const open = new Set(this.openPathTableKeys());
    if (!open.delete(key)) open.add(key);
    this.openPathTableKeys.set(open);
  }

  togglePathTableAndLoadRules(id: string): void {
    this.togglePathTable(id);
    if (this.openPathTableKeys().has(id)) this.loadAttributeRules(id);
  }

  shownPaths(id: string): PathRule[] {
    return (this.rulesOrErrorByAttributeId().get(id)?.rules ?? []).slice(0, this.shownPathCounts().get(id) ?? PATHS_PER_PAGE);
  }

  showMorePaths(id: string): void {
    this.shownPathCounts.set(new Map(this.shownPathCounts()).set(id, this.shownPaths(id).length + PATHS_PER_PAGE));
  }

  pathBuildProgressText(path: PathRule): string {
    if (path.count_children_separately) return 'Counted per subpath';
    if (path.successful_builds_before_skip == null) return 'Always builds';
    return `${path.successful_changes_since_failure} of ${path.successful_builds_before_skip}`;
  }

  openNewRuleDialog(target: AttributeRulesResponse | AttributeRuleCard = { attributes: [], rules: [] }): void {
    this.newRule =
      'id' in target
        ? { attributes: '', path: '', rule: 'always_build_attribute_on_path_change' }
        : { attributes: this.joinWildcardPatterns(target.attributes), path: '', rule: 'ignore_path_changes' };
    this.submitAttempted.set(false);
    this.dialogError.set(null);
    this.newPathRuleTarget.set(target);
  }

  createsNewWildcard(): boolean {
    const target = this.newPathRuleTarget();
    return !!target && 'rules' in target && !target.rules.length;
  }

  saveNewRule(): void {
    const target = this.newPathRuleTarget();
    this.submitAttempted.set(true);
    if (!target || this.newPathError || (this.createsNewWildcard() && this.newWildcardError)) return;
    this.dialogError.set(null);
    if ('rules' in target) return this.saveAddedPathRule();
    this.savePathRule(target, this.normalizedNewRulePath, this.newRule.rule, (error) =>
      this.dialogError.set(apiErrorMessage(error, 'Failed to save the rule.')),
    );
  }

  private saveAddedPathRule(): void {
    if (this.saving()) return;
    const added: ConfiguredPathRule = { attributes: this.newRule.attributes.split(','), path: this.normalizedNewRulePath, rule: this.newRule.rule };
    this.saving.set(true);
    this.updateTaskRules((task) => ({ skip_path_rules: replaceOrAppendPathRule(task.skip_path_rules, added) })).subscribe({
      next: ({ skip_path_rules }) => {
        this.saving.set(false);
        this.pathRules.set(skip_path_rules);
        this.newPathRuleTarget.set(null);
        this.notify.success('Rule saved');
        this.loadAttributes();
      },
      error: (error: unknown) => {
        this.saving.set(false);
        this.dialogError.set(apiErrorMessage(error, 'Failed to save the rule.'));
      },
    });
  }

  changePathRule(attribute: AttributeRulesResponse, path: PathRule, rule: PathChangeRule): void {
    const before = path.rule;
    path.rule = rule;
    this.savePathRule(attribute, path.path, rule, (error) => {
      path.rule = before;
      this.notify.failure('Failed to save the rule.', error);
    });
  }

  savePathRule(
    attribute: AttributeRulesResponse,
    path: string,
    rule: PathChangeRule,
    showError: (error: unknown) => void,
  ): void {
    if (this.saving()) return;
    this.saving.set(true);
    this.tasksService
      .setAttributeRule(this.projectName, this.taskName, { attribute_build_learning: attribute.id, path, rule })
      .subscribe({
        next: () => {
          this.saving.set(false);
          this.newPathRuleTarget.set(null);
          this.notify.success('Rule saved');
          if (this.openPathTableKeys().has(attribute.id)) this.loadAttributeRules(attribute.id);
        },
        error: (error: unknown) => {
          this.saving.set(false);
          showError(error);
        },
      });
  }
}
