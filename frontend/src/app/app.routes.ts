/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { inject } from '@angular/core';
import { Route, Routes } from '@angular/router';
import { AuthService } from '@core/services/auth.service';
import { ConfigService } from '@core/services/config.service';
import { links, type MembersPageTab } from '@shared/routing';
import { authGuard, redirectSignedInUserToDashboardGuard } from '@core/guards/auth.guard';
import { adminGuard } from '@core/guards/admin.guard';
import { publicListingGuard } from '@core/guards/public-listing.guard';
import {
  buildOrEvaluationAccessGuard,
  entryPointEvalQueryParameterMissingGuard,
  execJobInTaskGuard,
  workerInProjectGuard,
} from '@core/guards/entity.guards';
import { unsavedChangesGuard } from '@core/guards/unsaved-changes.guard';
import { ErrorPageComponent } from './features/errors/error-page/error-page.component';
import { taskAccessResolver } from '@core/resolvers/task-access.resolver';
import { cacheAccessResolver, shouldRefetchCacheRecordOnCacheNameOrCacheRecordPageChange } from '@core/resolvers/cache-access.resolver';
import { projectAccessResolver } from '@core/resolvers/project-access.resolver';
import { evaluationAccessResolver } from '@core/resolvers/evaluation-access.resolver';
import { teamAccessResolver } from '@core/resolvers/team-access.resolver';

const projectAndCacheMembersPageTabs: MembersPageTab[] = ['people', 'teams', 'pending', 'roles'];

function getMembersPageTabRoutesForPathPrefix(prefix: string, tabs: MembersPageTab[], extra: Route): Route[] {
  return [
    { path: prefix, pathMatch: 'full', redirectTo: `${prefix}/people` },
    ...tabs.map((tab): Route => ({
      path: `${prefix}/${tab}`,
      title: 'Members',
      data: { membersPageTab: tab },
      loadComponent: () => import('./shared/members-page/members-page.component').then((m) => m.MembersPageComponent),
      ...extra,
    })),
  ];
}

export const routes: Routes = [
  // Authentication routes (public)
  {
    path: 'account',
    children: [
      { path: '', pathMatch: 'full', redirectTo: 'login' },
      {
        path: 'login',
        title: 'Sign In',
        loadComponent: () =>
          import('./features/auth/login/login.component').then((m) => m.LoginComponent),
      },
      {
        path: 'register',
        title: 'Sign Up',
        canActivate: [redirectSignedInUserToDashboardGuard],
        loadComponent: () =>
          import('./features/auth/register/register.component').then((m) => m.RegisterComponent),
      },
      {
        path: 'verify-email',
        title: 'Email Address',
        loadComponent: () =>
          import('./features/auth/verify-email/verify-email.component').then((m) => m.VerifyEmailComponent),
      },
      {
        path: 'reset-password',
        title: 'Reset Password',
        loadComponent: () =>
          import('./features/auth/reset-password/reset-password.component').then((m) => m.ResetPasswordComponent),
      },
      {
        path: 'oidc-callback',
        loadComponent: () =>
          import('./features/auth/oidc-callback/oidc-callback.component').then(
            (m) => m.OidcCallbackComponent
          ),
      },
      {
        path: 'cli-authorize',
        title: 'Authorize CLI',
        loadComponent: () =>
          import('./features/auth/cli-authorize/cli-authorize.component').then(
            (m) => m.CliAuthorizeComponent
          ),
      },
    ],
  },

  // Project pages open to anonymous visitors of a public project
  {
    path: 'project/:project',
    children: [
      // Project detail (public)
      {
        path: '',
        title: 'Project',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/project-detail/project-detail.component').then(
            (m) => m.ProjectDetailComponent
          ),
      },

      {
        path: 'connect',
        title: 'Connect repository',
        canActivate: [authGuard],
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/tasks/connect-repository/connect-repository.component').then(
            (m) => m.ConnectRepositoryComponent,
          ),
      },

      {
        path: 'releases',
        title: 'Releases',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/releases/project-releases/project-releases.component').then(
            (m) => m.ProjectReleasesComponent,
          ),
      },

      // Task tree with parent layout + access resolver
      {
        path: 'task/:task',
        loadComponent: () =>
          import('./features/tasks/task-layout/task-layout.component').then(
            (m) => m.TaskLayoutComponent,
          ),
        resolve: { taskAccess: taskAccessResolver },
        runGuardsAndResolvers: 'paramsChange',
        children: [
          {
            path: '',
            title: 'Task',
            loadComponent: () =>
              import('./features/tasks/task-detail/task-detail.component').then(
                (m) => m.TaskDetailComponent,
              ),
          },
          {
            path: 'metrics',
            title: 'Task Metrics',
            loadComponent: () =>
              import('./features/tasks/task-metrics/task-metrics.component').then(
                (m) => m.TaskMetricsComponent,
              ),
          },
          {
            path: 'entry-point-metrics',
            title: 'Entry Point Metrics',
            canActivate: [entryPointEvalQueryParameterMissingGuard],
            loadComponent: () =>
              import('./features/tasks/entry-point-metrics/entry-point-metrics.component').then(
                (m) => m.EntryPointMetricsComponent,
              ),
          },
          {
            path: 'settings',
            title: 'Task Settings',
            canActivate: [authGuard],
            canDeactivate: [unsavedChangesGuard],
            resolve: { projectAccess: projectAccessResolver },
            loadComponent: () =>
              import('./features/tasks/task-settings/task-settings.component').then(
                (m) => m.TaskSettingsComponent,
              ),
          },
          {
            path: 'repository',
            title: 'Task Repository',
            canActivate: [authGuard],
            canDeactivate: [unsavedChangesGuard],
            loadComponent: () =>
              import('./features/tasks/task-repository/task-repository.component').then(
                (m) => m.TaskRepositoryComponent,
              ),
          },
          {
            path: 'triggers',
            title: 'Task Triggers',
            canActivate: [authGuard],
            resolve: { projectAccess: projectAccessResolver },
            loadComponent: () =>
              import('./features/tasks/task-triggers/task-triggers.component').then(
                (m) => m.TaskTriggersComponent,
              ),
          },
          {
            path: 'actions',
            title: 'Task Actions',
            canActivate: [authGuard],
            loadComponent: () =>
              import('./features/tasks/task-actions/task-actions.component').then(
                (m) => m.TaskActionsComponent,
              ),
          },
          {
            path: 'exec/:job',
            title: 'Exec job',
            canActivate: [execJobInTaskGuard],
            data: { hideFooter: true },
            loadComponent: () =>
              import('./features/exec-jobs/exec-job-page/exec-job-page.component').then(
                (m) => m.ExecJobPageComponent,
              ),
          },
          {
            path: 'flake-inputs',
            title: 'Task Flake Inputs',
            canActivate: [authGuard],
            loadComponent: () =>
              import('./features/tasks/task-flake-inputs/task-flake-inputs.component').then(
                (m) => m.TaskFlakeInputsComponent,
              ),
          },
          {
            path: 'attribute-rules',
            title: 'Task Skip Rules',
            canActivate: [authGuard],
            canDeactivate: [unsavedChangesGuard],
            loadComponent: () =>
              import('./features/tasks/task-attribute-rules/task-attribute-rules.component').then(
                (m) => m.TaskAttributeRulesComponent,
              ),
          },
          {
            path: 'releases',
            title: 'Releases',
            data: { hideGradientLogo: true },
            loadComponent: () =>
              import('./features/releases/task-product-releases/task-product-releases.component').then(
                (m) => m.TaskProductReleasesComponent,
              ),
          },
          {
            path: 'releases/:product/settings',
            title: 'Product Settings',
            data: { hideGradientLogo: true },
            canDeactivate: [unsavedChangesGuard],
            loadComponent: () =>
              import('./features/releases/product-settings/product-settings.component').then(
                (m) => m.ProductSettingsComponent,
              ),
          },
          {
            path: 'releases/:product/:release',
            data: { hideGradientLogo: true },
            title: 'SBOM',
            canDeactivate: [unsavedChangesGuard],
            loadComponent: () =>
              import('./features/releases/release-sbom-page/release-sbom-page.component').then(
                (m) => m.ReleaseSbomPageComponent,
              ),
          },
        ],
      },

      // Build / evaluation utility routes (no layout)
      {
        path: 'artefacts/:buildId',
        canActivate: [buildOrEvaluationAccessGuard],
        title: 'Build Artefacts',
        data: { hideFooter: true },
        loadComponent: () =>
          import('./features/evaluations/build-artefacts/build-artefacts.component').then(
            (m) => m.BuildArtefactsComponent
          ),
      },
      {
        path: 'graph/:buildId',
        redirectTo: 'dependency-tree/:buildId',
      },
      {
        path: 'dependency-tree/:buildId',
        canActivate: [buildOrEvaluationAccessGuard],
        title: 'Dependency Tree',
        data: { hideFooter: true },
        loadComponent: () =>
          import('./features/evaluations/dependency-tree/dependency-tree.component').then(
            (m) => m.DependencyTreeComponent
          ),
      },
      {
        path: 'closure/:kind/:id',
        canActivate: [buildOrEvaluationAccessGuard],
        title: 'Closure',
        data: { hideFooter: true },
        loadComponent: () =>
          import('./features/evaluations/closure-graph/closure-graph.component').then(
            (m) => m.ClosureGraphComponent
          ),
      },
      {
        path: 'log/:evaluationId',
        title: 'Evaluation log',
        resolve: { evaluationAccess: evaluationAccessResolver },
        data: { hideFooter: true },
        loadComponent: () =>
          import('./features/evaluations/evaluation-log/evaluation-log.component').then(
            (m) => m.EvaluationLogComponent
          ),
      },
      {
        path: 'summary/:evaluationId',
        title: 'Evaluation Summary',
        resolve: { evaluationAccess: evaluationAccessResolver },
        loadComponent: () =>
          import('./features/evaluations/evaluation-summary/evaluation-summary.component').then(
            (m) => m.EvaluationSummaryComponent
          ),
      },
    ],
  },

  // Cache tree with parent layout + access resolver
  {
    path: 'caches/:cache',
    loadComponent: () =>
      import('./features/caches/cache-layout/cache-layout.component').then(
        (m) => m.CacheLayoutComponent,
      ),
    resolve: { cacheAccess: cacheAccessResolver },
    runGuardsAndResolvers: shouldRefetchCacheRecordOnCacheNameOrCacheRecordPageChange,
    children: [
      {
        path: '',
        title: 'Cache',
        loadComponent: () =>
          import('./features/caches/cache-detail/cache-detail.component').then(
            (m) => m.CacheDetailComponent,
          ),
      },
      {
        path: 'settings',
        title: 'Cache Settings',
        canActivate: [authGuard],
        canDeactivate: [unsavedChangesGuard],
        loadComponent: () =>
          import('./features/caches/cache-settings/cache-settings.component').then(
            (m) => m.CacheSettingsComponent,
          ),
      },
      {
        path: 'upstream-caches',
        title: 'Upstream Caches',
        canActivate: [authGuard],
        loadComponent: () =>
          import('./features/caches/upstream-caches/upstream-caches.component').then(
            (m) => m.UpstreamCachesComponent,
          ),
      },
      {
        path: 'api-keys',
        title: 'Cache API Keys',
        canActivate: [authGuard],
        loadComponent: () =>
          import('./features/caches/cache-api-keys/cache-api-keys.component').then(
            (m) => m.CacheApiKeysComponent,
          ),
      },
      {
        path: 'nars',
        title: 'Cache packages',
        loadComponent: () =>
          import('./features/caches/cache-nars/cache-nars.component').then(
            (m) => m.CacheNarsComponent,
          ),
      },
      ...getMembersPageTabRoutesForPathPrefix('members', projectAndCacheMembersPageTabs, { canActivate: [authGuard] }),
      {
        path: 'subscriptions',
        title: 'Cache Subscriptions',
        canActivate: [authGuard],
        loadComponent: () =>
          import('./features/caches/cache-subscriptions/cache-subscriptions.component').then(
            (m) => m.CacheSubscriptionRequestsComponent,
          ),
      },
      {
        path: 'webhooks',
        title: 'Cache event notifications',
        canActivate: [authGuard],
        data: { webhookScope: 'cache' },
        loadComponent: () =>
          import('./features/webhooks/webhooks.component').then((m) => m.WebhooksComponent),
      },
      {
        path: 'notices',
        title: 'Cache notices',
        canActivate: [authGuard],
        data: { noticeScope: 'cache' },
        loadComponent: () => import('./features/notices/notices.component').then((m) => m.ScopeNoticesComponent),
      },
    ],
  },

  // Public-browsable list routes
  {
    path: 'projects',
    title: 'Projects',
    canActivate: [publicListingGuard],
    loadComponent: () =>
      import('./features/projects/project-list/project-list.component').then(
        (m) => m.ProjectListComponent
      ),
  },
  {
    path: 'caches',
    title: 'Caches',
    canActivate: [publicListingGuard],
    loadComponent: () =>
      import('./features/caches/cache-list/cache-list.component').then(
        (m) => m.CacheListComponent
      ),
  },

  // Protected routes (require authentication)
  {
    path: '',
    canActivate: [authGuard],
    children: [
      // Dashboard
      {
        path: '',
        title: 'Dashboard',
        loadComponent: () =>
          import('./features/dashboard/dashboard.component').then((m) => m.DashboardComponent),
      },

      {
        path: 'projects/new',
        title: 'Create project',
        loadComponent: () =>
          import('./features/projects/create-project-from-repository/create-project-from-repository.component').then(
            (m) => m.CreateProjectFromRepositoryComponent,
          ),
      },

      {
        path: 'github-app/installed',
        title: 'GitHub App installed',
        loadComponent: () =>
          import('./features/github-app/github-app-setup-redirect.component').then((m) => m.GitHubAppSetupRedirectComponent),
      },

      {
        path: 'board',
        loadChildren: () => import('./features/board/board.routes').then((m) => m.BOARD_ROUTES),
      },

      // Projects
      {
        path: 'project/:project/settings',
        title: 'Project Settings',
        resolve: { projectAccess: projectAccessResolver },
        canDeactivate: [unsavedChangesGuard],
        loadComponent: () =>
          import('./features/projects/project-settings/project-settings.component').then(
            (m) => m.ProjectSettingsComponent
          ),
      },
      ...getMembersPageTabRoutesForPathPrefix('project/:project/members', projectAndCacheMembersPageTabs, {
        resolve: { projectAccess: projectAccessResolver },
      }),

      // Workers
      {
        path: 'project/:project/workers',
        title: 'Workers',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/workers/workers.component').then(
            (m) => m.WorkersComponent
          ),
      },
      {
        path: 'project/:project/workers/:workerId/metrics',
        title: 'Worker Metrics',
        canActivate: [workerInProjectGuard],
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/workers/worker-metrics/worker-metrics.component').then(
            (m) => m.WorkerMetricsComponent
          ),
      },

      // Teams
      {
        path: 'teams',
        title: 'Teams',
        loadComponent: () =>
          import('./features/teams/teams-list/teams-list.component').then((m) => m.TeamsListComponent),
      },
      {
        path: 'team/:team',
        title: 'Team',
        resolve: { teamAccess: teamAccessResolver },
        loadComponent: () =>
          import('./features/teams/team-overview/team-overview.component').then((m) => m.TeamOverviewComponent),
      },
      {
        path: 'team/:team/settings',
        title: 'Team Settings',
        resolve: { teamAccess: teamAccessResolver },
        canDeactivate: [unsavedChangesGuard],
        loadComponent: () =>
          import('./features/teams/team-settings/team-settings.component').then((m) => m.TeamSettingsComponent),
      },
      ...getMembersPageTabRoutesForPathPrefix('team/:team/members', ['people', 'pending'], {
        resolve: { teamAccess: teamAccessResolver },
      }),
      {
        path: 'team/:team/webhooks',
        title: 'Team event notifications',
        resolve: { teamAccess: teamAccessResolver },
        data: { webhookScope: 'team' },
        loadComponent: () =>
          import('./features/webhooks/webhooks.component').then((m) => m.WebhooksComponent),
      },
      {
        path: 'team/:team/git-host-connections',
        title: 'Git host connections',
        resolve: { teamAccess: teamAccessResolver },
        loadComponent: () =>
          import('./features/teams/team-git-host-connections/team-git-host-connections.component').then(
            (m) => m.TeamGitHostConnectionsComponent
          ),
      },

      {
        path: 'project/:project/git-host-connections',
        title: 'Git host connections',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/git-host-connections/project-git-host-connections.component').then(
            (m) => m.ProjectGitHostConnectionsComponent
          ),
      },

      {
        path: 'project/:project/secrets',
        title: 'Secrets',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/secrets/secrets.component').then((m) => m.SecretsComponent),
      },

      {
        path: 'project/:project/keys',
        title: 'API Keys and SSH Keys',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/project-keys/project-keys.component').then((m) => m.ProjectKeysComponent),
      },

      {
        path: 'project/:project/repositories',
        title: 'Self-Managed Repositories',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/project-repositories/project-repositories.component').then((m) => m.ProjectRepositoriesComponent),
      },
      {
        path: 'project/:project/repositories/:repositoryId',
        title: 'Project Repository',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/project-repositories/project-repository.component').then((m) => m.ProjectRepositoryComponent),
      },

      {
        path: 'project/:project/nix-channels',
        title: 'Nix channels',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/nix-channels/nix-channels.component').then((m) => m.NixChannelsComponent),
      },

      {
        path: 'project/:project/sbom',
        data: { hideGradientLogo: true },
        title: 'SBOM',
        resolve: { projectAccess: projectAccessResolver },
        canDeactivate: [unsavedChangesGuard],
        loadComponent: () =>
          import('./features/projects/project-sbom/project-sbom-settings.component').then((m) => m.ProjectSbomSettingsComponent),
      },

      // Event notifications
      {
        path: 'project/:project/webhooks',
        title: 'Event notifications',
        data: { webhookScope: 'project' },
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/webhooks/webhooks.component').then((m) => m.WebhooksComponent),
      },
      {
        path: 'project/:project/notices',
        title: 'Notices',
        data: { noticeScope: 'project' },
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () => import('./features/notices/notices.component').then((m) => m.ScopeNoticesComponent),
      },

      // Cache Subscriptions
      {
        path: 'project/:project/caches',
        title: 'Cache Subscriptions',
        resolve: { projectAccess: projectAccessResolver },
        loadComponent: () =>
          import('./features/projects/cache-subscriptions/cache-subscriptions.component').then(
            (m) => m.CacheSubscriptionsComponent
          ),
      },

      // Settings
      { path: 'settings', pathMatch: 'full', redirectTo: 'settings/profile' },
      {
        path: 'settings/profile',
        title: 'Profile',
        canDeactivate: [unsavedChangesGuard],
        loadComponent: () =>
          import('./features/settings/profile/profile.component').then(
            (m) => m.ProfileComponent
          ),
      },
      {
        path: 'settings/keys',
        title: 'API Keys',
        loadComponent: () =>
          import('./features/settings/api-keys/api-keys.component').then(
            (m) => m.ApiKeysComponent
          ),
      },
      {
        path: 'settings/ssh-keys',
        title: 'SSH Keys',
        canActivate: [() => inject(ConfigService).sshEnabled || links.settings()],
        loadComponent: () =>
          import('./features/settings/ssh-keys/ssh-keys.component').then(
            (m) => m.SshKeysComponent
          ),
      },
      {
        path: 'settings/sessions',
        title: 'Sessions',
        loadComponent: () =>
          import('./features/settings/sessions/sessions.component').then(
            (m) => m.SessionsComponent
          ),
      },
      {
        path: 'settings/invites',
        title: 'Requests',
        loadComponent: () =>
          import('./features/settings/invites/invites.component').then(
            (m) => m.RequestsPageComponent
          ),
      },
      {
        path: 'settings/access',
        title: 'Access',
        loadComponent: () =>
          import('./features/settings/access/settings-access.component').then((m) => m.SettingsAccessComponent),
      },
    ],
  },

  {
    path: 'admin/webhooks',
    title: 'Event notifications (admin)',
    canActivate: [authGuard, adminGuard],
    data: { webhookScope: 'instance' },
    loadComponent: () =>
      import('./features/webhooks/webhooks.component').then((m) => m.WebhooksComponent),
  },
  ...['admin/github-app', 'admin/git-hosts'].map((path) => ({ path, redirectTo: 'admin/git-host-connections' })),
  ...['admin/users', 'admin/users/:username/access'].map((path) => ({
    path,
    title: 'User access (admin)',
    canActivate: [authGuard, adminGuard],
    loadComponent: () =>
      import('./features/admin/user-access/admin-user-access.component').then((m) => m.AdminUserAccessComponent),
  })),
  {
    path: 'admin',
    canActivate: [authGuard, adminGuard],
    loadChildren: () => import('./features/admin/admin.routes').then((m) => m.ADMIN_ROUTES),
  },

  // Public page for customers of a company
  {
    path: 'sbom/:id',
    data: { hideHeader: true, hideFooter: true, hideGradientLogo: true, showErrorsInPage: true },
    loadComponent: () =>
      import('./features/releases/published-sbom-files/published-sbom-files.component').then((m) => m.PublishedSbomFilesComponent),
  },

  // Style guide: reference for developers. No links point to this route. Production builds omit the route.
  ...(typeof ngDevMode === 'undefined' || ngDevMode
    ? [{
        path: 'styleguide',
        loadChildren: () =>
          import('./features/styleguide/styleguide.routes').then((m) => m.STYLEGUIDE_ROUTES),
      }]
    : []),

  // Error pages
  {
    path: 'error/403',
    title: (route) => (route.queryParamMap.get('only') === 'admin' ? 'Admin Only' : 'Access Denied'),
    data: { code: 403 },
    component: ErrorPageComponent,
  },
  {
    path: 'error/404',
    title: (route) =>
      route.queryParamMap.has('kind') && !inject(AuthService).user()?.superuser ? 'Not Found or Access Denied' : 'Page Not Found',
    data: { code: 404 },
    component: ErrorPageComponent,
  },
  {
    path: 'error/429',
    title: 'Too Many Requests',
    data: { code: 429 },
    component: ErrorPageComponent,
  },
  {
    path: 'error/500',
    title: 'Internal Server Error',
    data: { code: 500 },
    component: ErrorPageComponent,
  },
  {
    path: 'error/502',
    title: 'Bad Gateway',
    data: { code: 502 },
    component: ErrorPageComponent,
  },
  {
    path: 'error/503',
    title: 'Service Unavailable',
    data: { code: 503 },
    component: ErrorPageComponent,
  },
  {
    path: 'error/504',
    title: 'Gateway Timeout',
    data: { code: 504 },
    component: ErrorPageComponent,
  },

  // 404 fallback
  {
    path: '**',
    title: 'Page Not Found',
    data: { code: 404 },
    component: ErrorPageComponent,
  },
];
