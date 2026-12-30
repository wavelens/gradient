/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { InteractivityChecker } from '@angular/cdk/a11y';
import { ComponentFixture, TestBed } from '@angular/core/testing';
import { HttpResponse } from '@angular/common/http';
import { Router, provideRouter } from '@angular/router';
import { Subject, of, throwError } from 'rxjs';
import { onTestFinished, vi } from 'vitest';
import type { EntryPointSummary, EvaluationSummary, Permission, ProductResponse, ReleaseSummary, TagBuildsResponse } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { EvaluationsService } from '@core/services/evaluations.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { TasksService } from '@core/services/tasks.service';
import type { CreateReleaseInput } from '@shared/evaluation';
import { buildProduct, buildReleaseEvaluation, buildReleasePackage, buildReleaseSummary } from '@shared/releases/release.testing';
import { CreateReleaseDialogComponent } from './create-release-dialog.component';

const gateway = 'packages.x86_64-linux.gateway';
const cli = 'packages.x86_64-linux.gateway-cli';

interface Answers {
  products?: ProductResponse[];
  evaluations?: EvaluationSummary[];
  packages?: EntryPointSummary[];
  tagBuilds?: Partial<TagBuildsResponse>;
  permissions?: Permission[];
  managed?: boolean;
}

function setup(answers: Answers = {}) {
  const evaluations = answers.evaluations ?? [buildReleaseEvaluation('e1')];
  const tagBuilds: TagBuildsResponse = { builds_tags: true, receives_git_host_events: true, initial_branch: 'main', ...answers.tagBuilds };
  const sbom = {
    getTaskProducts: vi.fn(() => of({ building_tags: [], products: answers.products ?? [] })),
    listFinishedReleaseReadyEvaluations: vi.fn(() => of(evaluations)),
    loadAllEntryPoints: vi.fn((_project: string, _task: string, _evaluation: string) => of(answers.packages ?? [buildReleasePackage('gateway')])),
    getTagBuilds: vi.fn((_project: string, _task: string, _patterns: readonly string[]) => of(tagBuilds)),
    createRelease: vi.fn(() => of<ReleaseSummary>(buildReleaseSummary({ id: 'created' }))),
  };
  const tasks = {
    getTaskInfo: vi.fn(() => of({ permissions: answers.permissions ?? ['editProducts', 'manageTriggers'], managed: answers.managed ?? false })),
    getEvaluationsByIds: vi.fn(() => of([buildReleaseEvaluation('old', { commit: 'aaaaaaa1', git_ref: 'v1.0.0' })])),
  };
  const downloadBuildSbom = vi.fn(() => of(new HttpResponse<Blob>({ body: null })));
  TestBed.configureTestingModule({
    imports: [CreateReleaseDialogComponent],
    providers: [
      provideRouter([]),
      { provide: SbomApiService, useValue: sbom },
      { provide: TasksService, useValue: tasks },
      { provide: EvaluationsService, useValue: { downloadBuildSbom } },
      { provide: NotifyService, useValue: { failure: vi.fn(), success: vi.fn() } },
    ],
  });
  const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
  const fixture = TestBed.createComponent(CreateReleaseDialogComponent);
  return { fixture, sbom, tasks, downloadBuildSbom, navigate };
}

async function settle(fixture: ComponentFixture<CreateReleaseDialogComponent>) {
  for (let round = 0; round < 3; round++) {
    fixture.detectChanges();
    await new Promise((resolve) => setTimeout(resolve));
  }
  fixture.detectChanges();
}

async function open(fixture: ComponentFixture<CreateReleaseDialogComponent>, input: Partial<CreateReleaseInput> = {}) {
  fixture.componentRef.setInput('release', { project: 'acme', task: 'demo', ...input });
  await settle(fixture);
}

const dialog = () => document.querySelector('.gr-dialog') as HTMLElement;
const text = () => (dialog().textContent ?? '').replace(/\s+/g, ' ');
const field = (id: string) => dialog().querySelector(`#${id}`) as HTMLInputElement;
const button = (label: string) => ([...dialog().querySelectorAll('button, a')] as HTMLButtonElement[]).find((el) => el.textContent?.includes(label));
const packageBoxes = () => [...dialog().querySelectorAll('fieldset fieldset gr-checkbox')] as HTMLElement[];
const box = (name: string) => packageBoxes().find((el) => el.querySelector('.package-name')?.textContent?.trim() === name)?.querySelector('input');
const ticked = () => packageBoxes().filter((el) => el.querySelector('input')!.checked).map((el) => el.querySelector('.package-name')!.textContent!.trim());

async function type(fixture: ComponentFixture<CreateReleaseDialogComponent>, id: string, value: string) {
  field(id).value = value;
  field(id).dispatchEvent(new Event('input'));
  await settle(fixture);
}

async function choose(fixture: ComponentFixture<CreateReleaseDialogComponent>, id: string, label: string) {
  field(id).click();
  await settle(fixture);
  const option = ([...document.querySelectorAll('[role=option]')] as HTMLElement[]).find((el) => el.textContent?.includes(label));
  option!.click();
  await settle(fixture);
}

const optionLabels = async (fixture: ComponentFixture<CreateReleaseDialogComponent>, id: string) => {
  field(id).click();
  await settle(fixture);
  const labels = ([...document.querySelectorAll('[role=option]')] as HTMLElement[]).map((el) => el.textContent!.trim());
  field(id).click();
  await settle(fixture);
  return labels;
};

describe('CreateReleaseDialogComponent', () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(new Date('2026-12-01T18:00:00'));
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  const gatewayProduct = buildProduct();
  const cliProduct = buildProduct({ id: 'cli-id', name: 'gateway-cli', packages: [cli], tag_patterns: ['gateway-cli-v*'] });
  const bothPackages = [buildReleasePackage('gateway'), buildReleasePackage('gateway-cli')];

  it('Create release on the next release of gateway-cli selects gateway-cli', async () => {
    const { fixture } = setup({ products: [gatewayProduct, cliProduct], packages: bothPackages });
    await open(fixture, { product: 'cli-id', evaluation: 'e1', packages: [cli] });
    expect(field('release-product').textContent).toContain('gateway-cli');
    expect(ticked()).toEqual(['gateway-cli']);
  });

  it('selects the product that contains the package, else New product with only this package', async () => {
    const { fixture } = setup({ products: [gatewayProduct, cliProduct], packages: [...bothPackages, buildReleasePackage('sensor')] });
    await open(fixture, { evaluation: 'e1', packages: [cli] });
    expect(field('release-product').textContent).toContain('gateway-cli');
    await open(fixture, { evaluation: 'e1', packages: ['packages.x86_64-linux.sensor'] });
    expect(field('release-product').textContent).toContain('New product');
    expect(field('release-product-name').value).toBe('sensor');
    expect(ticked()).toEqual(['sensor']);
  });

  it.each([
    { derivation_path: 'aaaa-gateway-server-2.4.0.drv', version: '2.4.0', name: 'gateway-server' },
    { derivation_path: 'aaaa-gateway-unstable-2026-11-02.drv', version: 'unstable-2026-11-02', name: 'gateway' },
    { derivation_path: 'aaaa-gateway-2.4.0.drv', version: null, name: 'gateway' },
    { derivation_path: 'aaaa-foo-2fa.drv', version: null, name: 'foo-2fa' },
    { derivation_path: 'aaaa-gateway-2026-11-02.drv', version: null, name: 'gateway' },
    { derivation_path: 'aaaa-gateway-3.drv', version: null, name: 'gateway' },
    { derivation_path: 'aaaa-default.drv', version: null, name: 'demo' },
  ])('suggests the product name $name for the attribute default', async ({ name, ...fields }) => {
    const { fixture } = setup({ packages: [buildReleasePackage('default', fields)] });
    await open(fixture, { evaluation: 'e1' });
    expect(field('release-product-name').value).toBe(name);
  });

  const manyPackages = Array.from({ length: 60 }, (_, i) => buildReleasePackage(`tool-${i}`));
  const systemPath = 'packages.x86_64-linux';

  it('lists 8 of 60 packages, finds the others by search and keeps the ones chosen there', async () => {
    const { fixture } = setup({ packages: manyPackages });
    await open(fixture, { evaluation: 'e1' });
    expect(packageBoxes()).toHaveLength(8);
    expect(ticked()).toEqual([]);
    expect(button('Create release')!.disabled || button('Create release')!.getAttribute('aria-disabled')).toBeTruthy();
    await type(fixture, 'package-search', 'tool-59');
    expect(packageBoxes()).toHaveLength(1);
    expect(button('Show all')).toBeUndefined();
    box('tool-59')!.click();
    await type(fixture, 'package-search', '');
    expect(packageBoxes()).toHaveLength(8);
    expect(ticked()).toEqual(['tool-59']);
    box('tool-59')!.click();
    await settle(fixture);
    expect(box('tool-59')).toBeDefined();
  });

  it('counts only toggled packages that match the search for the short list', async () => {
    const { fixture } = setup({ packages: manyPackages });
    await open(fixture, { evaluation: 'e1' });
    for (let index = 20; index < 32; index++) {
      await type(fixture, 'package-search', `tool-${index}`);
      box(`tool-${index}`)!.click();
    }
    await type(fixture, 'package-search', 'tool-4');
    expect(packageBoxes()).toHaveLength(8);
    expect(button('Show all 11')).toBeDefined();
  });

  it('moves the focus to the search when all newly shown packages are unavailable', async () => {
    const packages = manyPackages.map((entryPoint, i) => (i > 7 ? { ...entryPoint, build_status: 'FailedPermanent' as const } : entryPoint));
    const { fixture } = setup({ packages });
    await open(fixture, { evaluation: 'e1' });
    button('Show all 60')!.click();
    await settle(fixture);
    expect(document.activeElement).toBe(field('package-search'));
  });

  it('lists the packages of the product first and all of them on request', async () => {
    const product = buildProduct({ packages: [`${systemPath}.tool-40`, `${systemPath}.tool-50`] });
    const packages = manyPackages.map((entryPoint, i) => (i === 6 ? { ...entryPoint, build_status: 'FailedPermanent' as const } : entryPoint));
    const { fixture } = setup({ products: [product], packages });
    await open(fixture, { evaluation: 'e1' });
    expect(packageBoxes()).toHaveLength(8);
    expect(ticked()).toEqual(['tool-40', 'tool-50']);
    button('Show all 60')!.click();
    await settle(fixture);
    expect(packageBoxes()).toHaveLength(60);
    expect(document.activeElement).toBe(box('tool-7'));
    expect(button('Show all')).toBeUndefined();
  });

  it('asks for product, build and version before the packages', async () => {
    const { fixture } = setup({ products: [gatewayProduct], packages: bothPackages });
    await open(fixture, { evaluation: 'e1' });
    const fields = [field('release-product'), field('release-build'), field('release-version'), packageBoxes()[0]];
    for (const [index, next] of fields.slice(1).entries()) {
      expect(fields[index].compareDocumentPosition(next) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    }
  });

  it('offers the plain SBOM only with exactly one ticked package', async () => {
    const { fixture, downloadBuildSbom } = setup({ packages: bothPackages });
    await open(fixture, { evaluation: 'e1', packages: [gateway] });
    button('Plain SBOM')!.click();
    expect(downloadBuildSbom).toHaveBeenCalledWith('build-gateway');
    box('gateway-cli')!.click();
    await settle(fixture);
    expect(button('Plain SBOM')).toBeUndefined();
  });

  it('fills version from tag, else from package', async () => {
    const evaluations = [buildReleaseEvaluation('main1'), buildReleaseEvaluation('tag1', { git_ref: 'v2.4.0' })];
    const { fixture } = setup({ evaluations, packages: [buildReleasePackage('gateway', { version: '2.5.0-dev' })] });
    await open(fixture, { evaluation: 'tag1' });
    expect(field('release-version').value).toBe('2.4.0');
    await open(fixture, { evaluation: 'main1' });
    expect(field('release-version').value).toBe('2.5.0-dev');
  });

  describe('while the packages load', () => {
    beforeEach(() => {
      const visible = vi.spyOn(InteractivityChecker.prototype, 'isVisible').mockReturnValue(true);
      onTestFinished(() => visible.mockRestore());
    });

    const openWhilePackagesLoad = async (answers: Answers = {}) => {
      const { fixture, sbom } = setup({ evaluations: [buildReleaseEvaluation('e1', { git_ref: 'main' })], ...answers });
      const evaluations = new Subject<EvaluationSummary[]>();
      const packages = new Subject<EntryPointSummary[]>();
      sbom.listFinishedReleaseReadyEvaluations.mockReturnValue(evaluations);
      sbom.loadAllEntryPoints.mockReturnValue(packages);
      const opener = document.body.appendChild(document.createElement('button'));
      onTestFinished(() => opener.remove());
      opener.focus();
      await open(fixture);
      return { fixture, evaluations, packages };
    };

    it('focuses the build, then suggests name and version of a first product', async () => {
      const { fixture, evaluations, packages } = await openWhilePackagesLoad();
      expect(dialog().querySelector('input')).toBeNull();
      evaluations.next([buildReleaseEvaluation('e1')]);
      await settle(fixture);
      expect(document.activeElement).toBe(field('release-build'));
      expect([field('release-product-name'), field('release-version')]).toEqual([null, null]);
      packages.next([buildReleasePackage('gateway', { version: '1.0.0' })]);
      await settle(fixture);
      expect(document.activeElement).toBe(field('release-build'));
      expect(field('release-product-name').value).toBe('gateway');
      expect(field('release-version').value).toBe('1.0.0');
      expect(button('Create release')!.getAttribute('aria-disabled')).toBeNull();
    });

    it('focuses the list of products and shows no version', async () => {
      const { fixture, evaluations } = await openWhilePackagesLoad({ products: [gatewayProduct] });
      evaluations.next([buildReleaseEvaluation('e1')]);
      await settle(fixture);
      expect(document.activeElement).toBe(field('release-product'));
      expect(field('release-version')).toBeNull();
    });

    it('keeps typed values after the choice of another build', async () => {
      const evaluations = [buildReleaseEvaluation('e1'), buildReleaseEvaluation('e2', { git_ref: 'v2.5.0' })];
      const { fixture, sbom } = setup({ evaluations });
      await open(fixture);
      await type(fixture, 'release-product-name', 'Edge gateway');
      const packages = new Subject<EntryPointSummary[]>();
      sbom.loadAllEntryPoints.mockReturnValue(packages);
      await choose(fixture, 'release-build', 'v2.5.0');
      expect(field('release-version')).toBeNull();
      expect(field('release-tag-patterns')).not.toBeNull();
      packages.next([buildReleasePackage('gateway')]);
      await settle(fixture);
      expect(field('release-product-name').value).toBe('Edge gateway');
      expect(field('release-version').value).toBe('2.5.0');
    });
  });

  it('accepts a typed version for a build whose packages cannot be loaded', async () => {
    const { fixture, sbom } = setup({ evaluations: [buildReleaseEvaluation('e1', { git_ref: 'main' })] });
    sbom.loadAllEntryPoints.mockReturnValue(throwError(() => new ApiError('Busy', 503)));
    await open(fixture);
    await type(fixture, 'release-version', '1.0.0');
    expect(field('release-version').value).toBe('1.0.0');
    expect(text()).toContain('Failed to load packages');
  });

  it('first product has a name field, later a list', async () => {
    const visible = vi.spyOn(InteractivityChecker.prototype, 'isVisible').mockReturnValue(true);
    onTestFinished(() => visible.mockRestore());
    const first = setup();
    await open(first.fixture);
    expect(field('release-product')).toBeNull();
    expect(field('release-product-name').value).toBe('gateway');

    TestBed.resetTestingModule();
    const later = setup({ products: [gatewayProduct] });
    await open(later.fixture);
    expect(await optionLabels(later.fixture, 'release-product')).toEqual(['gateway', 'New product']);
    expect(field('release-product-name')).toBeNull();
    await choose(later.fixture, 'release-product', 'New product');
    expect(field('release-product-name')).not.toBeNull();
  });

  it('Built from selects the opened evaluation, else the newest that built a package', async () => {
    const nothingBuilt = { completed: 0, failed: 1, building: 0, queued: 0, substituted: 0, aborted: 0, dependency_failed: 0 };
    const evaluations = [
      buildReleaseEvaluation('failed', { commit: 'bbbbbbb1', status: 'Failed', builds: nothingBuilt }),
      buildReleaseEvaluation('branch', { commit: 'ccccccc1', git_ref: 'feature' }),
      buildReleaseEvaluation('main', { commit: '3f9c1aa0' }),
    ];
    const { fixture, tasks, sbom } = setup({ evaluations });
    await open(fixture);
    expect(field('release-build').textContent).toContain('main, 3f9c1aa0, today');
    expect(sbom.loadAllEntryPoints.mock.calls.map((call) => call[2])).toEqual(['main']);
    await open(fixture, { evaluation: 'branch' });
    expect(field('release-build').textContent).toContain('feature, ccccccc1');
    expect(tasks.getEvaluationsByIds).not.toHaveBeenCalled();
    await open(fixture, { evaluation: 'old' });
    expect(tasks.getEvaluationsByIds).toHaveBeenCalledWith('acme', 'demo', ['old']);
    expect(field('release-build').textContent).toContain('v1.0.0');
  });

  it('shows commit 3f9c1aa without a branch', async () => {
    const { fixture } = setup({ evaluations: [buildReleaseEvaluation('e1', { git_ref: null })] });
    await open(fixture);
    expect(field('release-build').textContent).toContain('commit 3f9c1aa0');
  });

  it('a package that was not built is disabled with Not built', async () => {
    const { fixture } = setup({ packages: [buildReleasePackage('gateway'), buildReleasePackage('broken', { build_status: 'FailedPermanent' })] });
    await open(fixture, { packages: ['packages.x86_64-linux.broken'] });
    expect(box('broken')!.disabled).toBe(true);
    expect(box('broken')!.checked).toBe(false);
    expect(text()).toContain('Not built');
  });

  it('an evaluation without packages says so', async () => {
    const { fixture } = setup({ packages: [] });
    await open(fixture);
    expect(text()).toContain('This evaluation found no packages');
    button('Create release')!.click();
    expect(TestBed.inject(SbomApiService).createRelease).not.toHaveBeenCalled();
  });

  it('reloads packages and version after another choice', async () => {
    const evaluations = [buildReleaseEvaluation('e2', { git_ref: 'v2.5.0' }), buildReleaseEvaluation('e1', { git_ref: 'v2.4.0', commit: 'ddddddd1' })];
    const { fixture, sbom } = setup({ evaluations });
    sbom.loadAllEntryPoints.mockImplementation((_project, _task, evaluation) => of([buildReleasePackage(evaluation === 'e2' ? 'gateway' : 'old-gateway')]));
    await open(fixture, { evaluation: 'e2' });
    expect(field('release-version').value).toBe('2.5.0');
    await choose(fixture, 'release-build', 'v2.4.0');
    expect(field('release-version').value).toBe('2.4.0');
    expect(ticked()).toEqual(['old-gateway']);
    await type(fixture, 'release-version', '9.9');
    await choose(fixture, 'release-build', 'v2.5.0');
    expect(field('release-version').value).toBe('9.9');
  });

  it('shows only the packages of the last chosen evaluation', async () => {
    const evaluations = [buildReleaseEvaluation('e2', { git_ref: 'v2.5.0' }), buildReleaseEvaluation('e1', { git_ref: 'v2.4.0' })];
    const { fixture, sbom } = setup({ evaluations });
    const slow = new Subject<EntryPointSummary[]>();
    sbom.loadAllEntryPoints.mockImplementation((_project, _task, evaluation) => (evaluation === 'e2' ? slow : of([buildReleasePackage('old-gateway')])));
    await open(fixture, { evaluation: 'e2' });
    await choose(fixture, 'release-build', 'v2.4.0');
    slow.next([buildReleasePackage('gateway')]);
    slow.complete();
    await settle(fixture);
    expect(ticked()).toEqual(['old-gateway']);
  });

  it('warns when no trigger builds tags, opens the new trigger in a new tab with the typed tags and Branches !*', async () => {
    const { fixture } = setup({ tagBuilds: { builds_tags: false } });
    await open(fixture);
    expect(text()).toContain('No trigger builds tags yet.');
    await type(fixture, 'release-tag-patterns', 'gateway-v*, !*-rc*');
    const link = button('Add trigger') as unknown as HTMLAnchorElement;
    expect(link.target).toBe('_blank');
    const url = new URL(link.href);
    expect(url.pathname).toBe('/project/acme/task/demo/triggers');
    expect(Object.fromEntries(url.searchParams)).toEqual({ new_trigger: 'reporter_push', branches: '!*', tags: 'gateway-v*, !*-rc*' });
  });

  it('warns for gateway-cli-v* when only v* is built', async () => {
    const { fixture, sbom } = setup();
    sbom.getTagBuilds.mockImplementation((_project, _task, patterns) =>
      of({ builds_tags: patterns.every((pattern) => pattern.startsWith('v') || pattern.startsWith('!')), receives_git_host_events: true, initial_branch: 'main' }));
    await open(fixture);
    expect(text()).not.toContain('No trigger builds tags yet.');
    await type(fixture, 'release-tag-patterns', 'gateway-cli-v*');
    await new Promise((resolve) => setTimeout(resolve, 350));
    await settle(fixture);
    expect(sbom.getTagBuilds).toHaveBeenLastCalledWith('acme', 'demo', ['gateway-cli-v*']);
    expect(text()).toContain('No trigger builds tags yet.');
  });

  it('checks the tag warning again on window focus', async () => {
    const { fixture, sbom } = setup({ tagBuilds: { builds_tags: false } });
    await open(fixture);
    expect(text()).toContain('No trigger builds tags yet.');
    sbom.getTagBuilds.mockReturnValue(of({ builds_tags: true, receives_git_host_events: true, initial_branch: 'main' }));
    window.dispatchEvent(new Event('focus'));
    await settle(fixture);
    expect(text()).not.toContain('No trigger builds tags yet.');
  });

  it('hides Add trigger without manageTriggers and says who can add the trigger', async () => {
    const { fixture } = setup({ tagBuilds: { builds_tags: false }, permissions: ['editProducts'] });
    await open(fixture);
    expect(button('Add trigger')).toBeUndefined();
    expect(text()).toContain('Ask someone who can manage triggers');
  });

  it('hides Add trigger for a managed task', async () => {
    const { fixture } = setup({ tagBuilds: { builds_tags: false }, managed: true });
    await open(fixture);
    expect(button('Add trigger')).toBeUndefined();
    expect(text()).toContain('Add it to the configuration of this server');
  });

  it('links to the Repository page when the task gets no Git host events', async () => {
    const { fixture } = setup({ tagBuilds: { builds_tags: true, receives_git_host_events: false }, permissions: ['editProducts', 'editTask'] });
    await open(fixture);
    expect(text()).toContain('Tags need a connection to the Git host');
    expect(button('Add trigger')).toBeUndefined();
    const link = button('Repository') as unknown as HTMLAnchorElement;
    expect(new URL(link.href).pathname).toBe('/project/acme/task/demo/repository');
  });

  it.each([
    ['without editTask', {}, 'Ask someone who can edit this task.'],
    ['of a managed task', { permissions: ['editProducts', 'editTask'], managed: true }, 'Add it to the configuration of this server.'],
  ] as [string, Answers, string][])('has no link to the Repository page %s', async (_, answers, nextStep) => {
    const { fixture } = setup({ ...answers, tagBuilds: { receives_git_host_events: false } });
    await open(fixture);
    expect(text()).toContain(`Tags need a connection to the Git host. ${nextStep}`);
    expect(button('Repository')).toBeUndefined();
  });

  it('opened from Releases it selects the newest finished evaluation', async () => {
    const { fixture } = setup({ evaluations: [buildReleaseEvaluation('new', { commit: 'eeeeeee1' }), buildReleaseEvaluation('older')] });
    await open(fixture);
    expect(field('release-build').textContent).toContain('main, eeeeeee1');
  });

  it('ticks the only package or the one it was opened from, else none', async () => {
    const one = setup();
    await open(one.fixture);
    expect(ticked()).toEqual(['gateway']);

    TestBed.resetTestingModule();
    const several = setup({ packages: bothPackages });
    await open(several.fixture);
    expect(ticked()).toEqual([]);
    await open(several.fixture, { packages: [cli] });
    expect(ticked()).toEqual(['gateway-cli']);
  });

  it('fills initial_branch for the next release and selects its newest build', async () => {
    const evaluations = [buildReleaseEvaluation('m1'), buildReleaseEvaluation('t1', { git_ref: 'trunk', commit: 'fffffff1' })];
    const { fixture } = setup({ evaluations, tagBuilds: { initial_branch: 'trunk' } });
    await open(fixture);
    expect(field('release-next-branch').value).toBe('trunk');
    expect(field('release-build').textContent).toContain('trunk, fffffff1');
  });

  it('2.4.0 exists already links to it', async () => {
    const { fixture, sbom } = setup({ products: [gatewayProduct] });
    sbom.createRelease.mockReturnValue(throwError(() => new ApiError('exists', 409, 'conflict', undefined, 'r240')));
    await open(fixture, { evaluation: 'e1' });
    await type(fixture, 'release-version', '2.4.0');
    button('Create release')!.click();
    await settle(fixture);
    expect(text()).toContain('2.4.0 exists already');
    const link = button('Open 2.4.0') as unknown as HTMLAnchorElement;
    expect(new URL(link.href).pathname).toBe('/project/acme/task/demo/releases/gateway-id/r240');
    await type(fixture, 'release-version', '2.4.1');
    expect(text()).not.toContain('exists already');
  });

  it('without a finished evaluation: Build the task first', async () => {
    const { fixture } = setup({ evaluations: [] });
    await open(fixture);
    expect(text()).toContain('Build the task first');
    expect(field('release-version')).toBeNull();
    expect(new URL((button('Open task') as unknown as HTMLAnchorElement).href).pathname).toBe('/project/acme/task/demo');
    expect(button('Create release')).toBeFalsy();
  });

  it('existing product: its packages are preselected, a change says Only for this release', async () => {
    const { fixture } = setup({ products: [gatewayProduct], packages: bothPackages });
    await open(fixture, { evaluation: 'e1' });
    expect(ticked()).toEqual(['gateway']);
    expect(text()).not.toContain('Only for this release');
    box('gateway-cli')!.click();
    await settle(fixture);
    expect(text()).toContain('Only for this release');
    const link = button('Product settings') as unknown as HTMLAnchorElement;
    expect(new URL(link.href).pathname).toBe('/project/acme/task/demo/releases/gateway-id/settings');
    expect(link.target).toBe('_blank');
  });

  it('asks before another build that was chosen is lost', async () => {
    const { fixture } = setup({ products: [gatewayProduct], evaluations: [buildReleaseEvaluation('e1'), buildReleaseEvaluation('e2', { commit: 'bbbbbbb2' })] });
    await open(fixture);
    await choose(fixture, 'release-build', 'bbbbbbb2');
    button('Cancel')!.click();
    await settle(fixture);
    expect(text()).toContain('Discard changes?');
  });

  it('keeps input after a server error', async () => {
    const { fixture, sbom } = setup();
    sbom.createRelease.mockReturnValue(throwError(() => new ApiError('The server is busy', 500)));
    await open(fixture, { evaluation: 'e1' });
    await type(fixture, 'release-product-name', 'Edge gateway');
    await type(fixture, 'release-version', '3.0');
    button('Create release')!.click();
    await settle(fixture);
    expect(text()).toContain('The server is busy');
    expect(field('release-product-name').value).toBe('Edge gateway');
    expect(field('release-version').value).toBe('3.0');
    expect(ticked()).toEqual(['gateway']);
  });

  it('refuses a version with characters that the server does not accept', async () => {
    const { fixture, sbom } = setup();
    await open(fixture, { evaluation: 'e1' });
    await type(fixture, 'release-version', '3.0 beta');
    button('Create release')!.click();
    expect(sbom.createRelease).not.toHaveBeenCalled();
    expect(text()).toContain('Use letters, digits and . _ + ~ -');
  });

  it('creates the product with the release and opens the page of the release', async () => {
    const { fixture, sbom, navigate } = setup();
    await open(fixture, { evaluation: 'e1' });
    await type(fixture, 'release-version', '2.4.0');
    button('Create release')!.click();
    await settle(fixture);
    expect(sbom.createRelease).toHaveBeenCalledWith('acme', 'demo', {
      product: { new: { name: 'gateway', packages: [gateway], tag_patterns: ['v*', '!*-rc*'], next_release_branch: 'main' } },
      version: '2.4.0',
      evaluation: 'e1',
      packages: [gateway],
    });
    expect(String(navigate.mock.calls[0][0])).toBe('/project/acme/task/demo/releases/gateway-id/created');
    expect(dialog()).toBeNull();
  });
});
