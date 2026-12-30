/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { Subject, of, throwError } from 'rxjs';
import { vi } from 'vitest';
import type { EvaluationSummary, Permission, ProductRequest, ProductResponse, TagBuildsResponse } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ConfirmService } from '@shared/confirm';
import { links } from '@shared/routing';
import { buildProduct, buildReleaseEvaluation, buildReleasePackage } from '@shared/releases/release.testing';
import { ProductSettingsComponent } from './product-settings.component';

const gateway = 'packages.x86_64-linux.gateway';
const cli = 'packages.x86_64-linux.gateway-cli';

interface Answers {
  product?: Partial<ProductResponse>;
  tagBuilds?: Partial<TagBuildsResponse>;
  permissions?: Permission[];
  evaluations?: EvaluationSummary[];
}

function setup(answers: Answers = {}) {
  const product = buildProduct(answers.product);
  const tagBuilds: TagBuildsResponse = { builds_tags: true, receives_git_host_events: true, initial_branch: 'main', ...answers.tagBuilds };
  const sbom = {
    getTaskProducts: vi.fn(() => of({ building_tags: [], products: [product] })),
    getTagBuilds: vi.fn((_project: string, _task: string, _patterns: readonly string[]) => of(tagBuilds)),
    listFinishedReleaseReadyEvaluations: vi.fn(() => of(answers.evaluations ?? [buildReleaseEvaluation('e2'), buildReleaseEvaluation('e1')])),
    loadAllEntryPoints: vi.fn((_project: string, _task: string, _evaluation: string) => of([buildReleasePackage('gateway'), buildReleasePackage('gateway-cli')])),
    updateProduct: vi.fn((_project: string, _task: string, _product: string, changes: ProductRequest) =>
      of({ ...product, ...changes, next_release_branch: changes.next_release_branch ?? product.next_release_branch } as ProductResponse)),
  };
  const permissions = answers.permissions ?? ['editProducts', 'manageTriggers'];
  const confirm = vi.fn(({ action }: { action: () => unknown }) => action());
  const notify = { failure: vi.fn(), success: vi.fn() };
  TestBed.configureTestingModule({
    imports: [ProductSettingsComponent],
    providers: [
      provideRouter([]),
      { provide: ActivatedRoute, useValue: {
        snapshot: { paramMap: convertToParamMap({ project: 'acme', task: 'demo', product: 'gateway-id' }) },
        parent: { data: of({ taskAccess: { task: { name: 'demo', permissions, managed: product.managed, role: 'Admin' } } }) },
      } },
      { provide: BreadcrumbsService, useValue: { task: vi.fn(() => []) } },
      { provide: SbomApiService, useValue: sbom },
      { provide: NotifyService, useValue: notify },
      { provide: ConfirmService, useValue: { confirm } },
    ],
  });
  const fixture = TestBed.createComponent(ProductSettingsComponent);
  return { fixture, sbom, confirm, notify, page: fixture.nativeElement as HTMLElement };
}

type Fixture = ComponentFixture<ProductSettingsComponent>;

async function settle(fixture: Fixture, milliseconds = 0) {
  for (let round = 0; round < 3; round++) {
    fixture.detectChanges();
    await new Promise((resolve) => setTimeout(resolve, round ? 0 : milliseconds));
  }
  fixture.detectChanges();
}

async function show(answers: Answers = {}) {
  const context = setup(answers);
  await settle(context.fixture);
  return context;
}

const clean = (el: Element | null | undefined) => (el?.textContent ?? '').replace(/\s+/g, ' ').trim();
const find = (page: HTMLElement, label: string) =>
  ([...page.querySelectorAll('button, a')] as HTMLButtonElement[]).find((el) => clean(el).includes(label));
const field = (page: HTMLElement, id: string) => page.querySelector(`#${id}`) as HTMLInputElement;

async function type(fixture: Fixture, id: string, value: string) {
  const input = field(fixture.nativeElement, id);
  input.value = value;
  input.dispatchEvent(new Event('input'));
  await settle(fixture);
}

async function click(fixture: Fixture, el: HTMLElement | undefined) {
  el!.click();
  await settle(fixture);
}

const tick = (fixture: Fixture, id: string) => click(fixture, field(fixture.nativeElement, id));

describe('ProductSettingsComponent', () => {
  afterEach(() => TestBed.resetTestingModule());

  it('warns next to the tag patterns when no trigger builds them, with Add trigger or the link to the Repository page', async () => {
    const { fixture, page, sbom } = await show({ tagBuilds: { builds_tags: false } });
    const link = find(page, 'Add trigger') as unknown as HTMLAnchorElement;
    expect(decodeURIComponent(link.getAttribute('href')!)).toBe(
      decodeURIComponent(links.taskTriggerCreate('acme', 'demo', 'reporter_push', { branches: ['!*'], tags: ['v*', '!*-rc*'] }).toString()),
    );
    await type(fixture, 'product-tag-patterns', 'gateway-v*');
    await settle(fixture, 350);
    expect(sbom.getTagBuilds).toHaveBeenLastCalledWith('acme', 'demo', ['gateway-v*']);
    TestBed.resetTestingModule();
    const polling = await show({ tagBuilds: { receives_git_host_events: false }, permissions: ['editProducts', 'editTask'] });
    expect(find(polling.page, 'Repository')?.getAttribute('href')).toBe(links.taskPage('acme', 'demo', 'repository').toString());
    TestBed.resetTestingModule();
    const without = await show({ tagBuilds: { receives_git_host_events: false } });
    expect(find(without.page, 'Repository')).toBeUndefined();
    expect(clean(without.page)).toContain('Tags need a connection to the Git host. Ask someone who can edit this task.');
  });

  it('does not ask which tags are built without editProducts', async () => {
    const { sbom } = await show({ permissions: [] });
    expect(sbom.getTagBuilds).not.toHaveBeenCalled();
  });

  it('an empty branch asks before the next release is deleted', async () => {
    const { fixture, page, sbom, confirm } = await show();
    confirm.mockReturnValueOnce(new Subject());
    await type(fixture, 'product-next-branch', ' ');
    await click(fixture, find(page, 'Save Changes'));
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ consequence: 'The next release is deleted. The answers of the project stay.' }));
    expect(sbom.updateProduct).not.toHaveBeenCalled();
    await click(fixture, find(page, 'Save Changes'));
    expect(sbom.updateProduct).toHaveBeenCalledWith('acme', 'demo', 'gateway-id', { next_release_branch: null });
  });

  it('saves each change', async () => {
    const { fixture, page, sbom, confirm, notify } = await show();
    const save = () => click(fixture, find(page, 'Save Changes'));
    const sent = () => sbom.updateProduct.mock.calls.at(-1)![3];
    expect(find(page, 'Save Changes')!.disabled).toBe(true);
    await type(fixture, 'product-name', ' gateway pro ');
    await save();
    expect(sent()).toEqual({ name: 'gateway pro' });
    await type(fixture, 'product-tag-patterns', 'v*, w*');
    await type(fixture, 'product-next-branch', 'stable');
    await save();
    expect(sent()).toEqual({ tag_patterns: ['v*', 'w*'], next_release_branch: 'stable' });
    await tick(fixture, 'product-publish-only-complete');
    await tick(fixture, 'product-public-page');
    await save();
    expect(sent()).toEqual({ publish_only_when_complete: true, public_page: true });
    await click(fixture, [...page.querySelectorAll('app-searchable-package-checklist input')].at(-1) as HTMLElement);
    await save();
    expect(sent()).toEqual({ packages: [gateway, cli] });
    expect(confirm).not.toHaveBeenCalled();
    expect(notify.success).toHaveBeenCalledTimes(4);
    expect(find(page, 'Save Changes')!.disabled).toBe(true);
  });

  it('changes whether an SBOM is attached to the release on the Git host', async () => {
    const { fixture, page, sbom } = await show();
    expect(clean(page)).toContain('Attach to the release on the Git host');
    expect(field(page, 'product-attach-to-git-host-release').checked).toBe(true);
    await tick(fixture, 'product-attach-to-git-host-release');
    await click(fixture, find(page, 'Save Changes'));
    expect(sbom.updateProduct).toHaveBeenLastCalledWith('acme', 'demo', 'gateway-id', { attach_to_git_host_release: false });
  });

  it('a managed product shows that nothing is attached and offers no change', async () => {
    const { page } = await show({ product: { managed: true, attach_to_git_host_release: false } });
    expect(field(page, 'product-attach-to-git-host-release')).toMatchObject({ checked: false, disabled: true });
  });

  it('keeps edits made while the save request runs and offers to save them', async () => {
    const { fixture, page, sbom } = await show();
    const answer = new Subject<ProductResponse>();
    sbom.updateProduct.mockReturnValueOnce(answer);
    await type(fixture, 'product-name', 'gateway pro');
    await click(fixture, find(page, 'Save Changes'));
    await type(fixture, 'product-tag-patterns', 'w*');
    answer.next(buildProduct({ name: 'gateway pro', next_release_branch: 'stable' }));
    answer.complete();
    await settle(fixture);
    expect(['product-name', 'product-tag-patterns', 'product-next-branch'].map((id) => field(page, id).value)).toEqual(['gateway pro', 'w*', 'stable']);
    expect(fixture.componentInstance.unsaved.changed()).toBe(true);
    await click(fixture, find(page, 'Save Changes'));
    expect(sbom.updateProduct).toHaveBeenLastCalledWith('acme', 'demo', 'gateway-id', { tag_patterns: ['w*'] });
  });

  it('keeps the input after an error of the server', async () => {
    const { fixture, page, sbom } = await show();
    sbom.updateProduct.mockReturnValueOnce(throwError(() => new ApiError('A product with this name exists already.', 409)));
    await type(fixture, 'product-name', 'other');
    await click(fixture, find(page, 'Save Changes'));
    expect(clean(page)).toContain('A product with this name exists already.');
    expect(field(page, 'product-name').value).toBe('other');
    expect(fixture.componentInstance.unsaved.changed()).toBe(true);
  });

  it('needs a name and a package', async () => {
    const { fixture, page, sbom } = await show();
    const disabledReason = () => clean(find(page, 'Save Changes')!.querySelector('[hidden]'));
    await click(fixture, page.querySelector('app-searchable-package-checklist input') as HTMLElement);
    expect(disabledReason()).toBe('Select at least one package');
    await type(fixture, 'product-name', ' ');
    expect(disabledReason()).toBe('Enter a name');
    expect(clean(page)).toContain('Enter a name.');
    expect(clean(page)).toContain('Select at least one package.');
    await click(fixture, find(page, 'Save Changes'));
    expect(sbom.updateProduct).not.toHaveBeenCalled();
  });

  it('lists the packages of the newest finished evaluation and marks the missing ones of the product', async () => {
    const { page, sbom } = await show({ product: { packages: ['packages.x86_64-linux.old-gateway'] } });
    expect(sbom.loadAllEntryPoints).toHaveBeenCalledWith('acme', 'demo', 'e2');
    expect([...page.querySelectorAll('.package-name')].map(clean)).toEqual(['gateway', 'gateway-cli', 'old-gateway']);
    expect([...page.querySelectorAll('app-searchable-package-checklist [role=group] > p')].map(clean)).toEqual(['packages.x86_64-linux']);
    expect(clean([...page.querySelectorAll('app-searchable-package-checklist gr-checkbox')].at(-1))).toContain('Not in the newest build');
  });

  it('keeps the packages of the product when the newest ones cannot be loaded', async () => {
    const { fixture, page, sbom } = setup();
    sbom.listFinishedReleaseReadyEvaluations.mockReturnValueOnce(throwError(() => new ApiError('Database is down', 500)));
    await settle(fixture);
    expect([...page.querySelectorAll('.package-name')].map(clean)).toEqual(['gateway']);
    await click(fixture, find(page, 'Try again'));
    expect([...page.querySelectorAll('.package-name')].map(clean)).toEqual(['gateway', 'gateway-cli']);
  });

  it('checks the tags after a pause also when the last check failed', async () => {
    const { fixture, sbom } = setup();
    sbom.getTagBuilds.mockReturnValueOnce(throwError(() => new ApiError('Database is down', 500)));
    await settle(fixture);
    for (const patterns of ['w', 'w*']) await type(fixture, 'product-tag-patterns', patterns);
    expect(sbom.getTagBuilds).toHaveBeenCalledTimes(1);
    await settle(fixture, 350);
    expect(sbom.getTagBuilds).toHaveBeenCalledTimes(2);
    expect(sbom.getTagBuilds).toHaveBeenLastCalledWith('acme', 'demo', ['w*']);
  });

  it('shows no customer link while the customer page is off', async () => {
    const { page } = await show({ product: { public_page: false } });
    expect(page.querySelector('gr-copy-field')).toBeNull();
    expect(clean(page)).toContain('The customer page is off');
  });

  it('shows and copies the customer link', async () => {
    const { page } = await show({ product: { public_page: true } });
    const copyField = page.querySelector('gr-copy-field') as HTMLElement;
    expect(copyField.querySelector('input')?.value ?? clean(copyField)).toContain('https://gradient.example/sbom/gateway-id');
    expect(copyField.querySelector('button')).not.toBeNull();
  });

  it('is read-only when managed', async () => {
    const { page } = await show({ product: { managed: true } });
    expect(field(page, 'product-name').disabled).toBe(true);
    expect(field(page, 'product-next-branch').disabled).toBe(true);
    expect(field(page, 'product-public-page').disabled).toBe(true);
    expect((page.querySelector('app-searchable-package-checklist input') as HTMLInputElement).disabled).toBe(true);
    expect(find(page, 'Save Changes')).toBeUndefined();
    expect(clean(page)).toContain('Managed');
  });

  it('is read-only without editProducts', async () => {
    const { page } = await show({ permissions: [] });
    expect(field(page, 'product-name').disabled).toBe(true);
    expect(find(page, 'Save Changes')).toBeUndefined();
  });

  it('says when the product does not exist and loads again after an error', async () => {
    const missing = setup();
    missing.sbom.getTaskProducts.mockReturnValue(of({ building_tags: [], products: [] }));
    await settle(missing.fixture);
    expect(clean(missing.page)).toContain('This product does not exist');
    expect(find(missing.page, 'Try Again')).toBeUndefined();
    TestBed.resetTestingModule();
    const { fixture, page, sbom } = setup();
    sbom.getTaskProducts.mockReturnValueOnce(throwError(() => new ApiError('Database is down', 500)));
    await settle(fixture);
    await click(fixture, find(page, 'Try Again'));
    expect(field(page, 'product-name').value).toBe('gateway');
  });
});
