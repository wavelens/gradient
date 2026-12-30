/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { InteractivityChecker } from '@angular/cdk/a11y';
import { ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, convertToParamMap, provideRouter } from '@angular/router';
import { Subject, of, throwError } from 'rxjs';
import { vi } from 'vitest';
import type { Permission, ProductReleasesResponse, ProductResponse, PublishSbomsRequest, ReleaseSbomResult, ReleaseState, ReleaseSummary, TaskProductsResponse } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { EvaluationsService } from '@core/services/evaluations.service';
import { LiveService } from '@core/services/live.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { TasksService } from '@core/services/tasks.service';
import { ConfirmService } from '@shared/confirm';
import { links } from '@shared/routing';
import { buildProduct, buildReleaseEvaluation, buildReleasePackage, buildReleaseSummary } from '@shared/releases/release.testing';
import { releaseSbomPageTestActions } from '../release-sbom-page/release-sbom-page-actions.testing';
import { buildPublishedSbomVersion } from '../release-sbom-page/sbom-page.testing';
import { releaseStateCases } from '../release-states.testing';
import { TaskProductReleasesComponent } from './task-product-releases.component';

const incomplete: ReleaseSummary['state'] = { type: 'ready', open_questions: 0, open_questions_can_change: false, all_packages_known: false };
const incompleteAfterReaderTimeout: ReleaseSummary['state'] = { ...incomplete, open_questions_can_change: true, has_unread_lock_files: false };
const nextRelease = (fields: Partial<ReleaseSummary> = {}) =>
  buildReleaseSummary({ id: 'next', version: null, git_ref: 'main', state: { type: 'ready', open_questions: 3, open_questions_can_change: false, all_packages_known: true }, ...fields });
const published = { document_version: 1, published_at: '2026-12-12T10:00:00', open_questions: 0 };

interface Answers {
  products?: ProductResponse[];
  buildingTags?: TaskProductsResponse['building_tags'];
  permissions?: Permission[];
  managed?: boolean;
  memberOf?: boolean;
}

function buildAnswer(answers: Answers): TaskProductsResponse {
  return {
    building_tags: answers.buildingTags ?? [],
    products: answers.products ?? [],
  };
}

function setup(answers: Answers = {}) {
  const frames = new Subject<unknown>();
  const changed = (release: string) => of(buildReleaseSummary({ id: release }));
  const sbom = {
    getTaskProducts: vi.fn(() => of(buildAnswer(answers))),
    getRelease: vi.fn((id: string) => changed(id)),
    getOlderReleases: vi.fn((_product: string, _before: string) => of<ProductReleasesResponse>({ releases: [], more_releases: false })),
    getChangedReleases: vi.fn((_product: string) => of<ReleaseSummary[]>([])),
    getTagBuilds: vi.fn(() => of({ builds_tags: true, receives_git_host_events: true, initial_branch: 'main' })),
    listFinishedReleaseReadyEvaluations: vi.fn(() => of([buildReleaseEvaluation('e1'), buildReleaseEvaluation('e2', { git_ref: 'v2.4.0', commit: 'bbbbbbb2' })])),
    loadAllEntryPoints: vi.fn(() => of([buildReleasePackage('gateway'), buildReleasePackage('gateway-cli')])),
    collectProduct: vi.fn((_product: string) => of(answers.products?.[0])),
    collectRelease: vi.fn(changed),
    updateRelease: vi.fn((id: string, _changes: object) => changed(id)),
    deleteRelease: vi.fn((_release: string) => of({ deleted: true })),
    deleteProduct: vi.fn((_project: string, _task: string, _product: string) => of({ deleted: true })),
    setUnlistedReason: vi.fn((id: string, _reason: string | null) => changed(id)),
    publishUpdates: vi.fn((_product: string, { releases }: PublishSbomsRequest) =>
      of(releases.map((release): ReleaseSbomResult => ({ release, published: buildPublishedSbomVersion({ document_version: 3 }), failure: null })))),
  };
  const permissions = answers.permissions ?? ['editProducts', 'manageTriggers'];
  const task = { name: 'gateway', display_name: 'Gateway', permissions, managed: answers.managed ?? false, role: 'Admin' };
  const confirm = vi.fn(({ action }: { action: () => unknown }) => action());
  const connect = vi.fn((_path: string, _changed: (open: boolean) => void) => frames.asObservable());
  TestBed.configureTestingModule({
    imports: [TaskProductReleasesComponent],
    providers: [
      provideRouter([]),
      { provide: ActivatedRoute, useValue: {
        snapshot: { paramMap: convertToParamMap({ project: 'acme', task: 'gateway' }), data: {} },
        parent: { data: of({ taskAccess: { task } }) },
      } },
      { provide: BreadcrumbsService, useValue: { task: vi.fn(() => []) } },
      { provide: SbomApiService, useValue: sbom },
      { provide: LiveService, useValue: { connect } },
      { provide: TasksService, useValue: { getTaskInfo: vi.fn(() => of(task)), getEvaluationsByIds: vi.fn(() => of([])) } },
      { provide: EvaluationsService, useValue: { downloadBuildSbom: vi.fn() } },
      { provide: NotifyService, useValue: { failure: vi.fn(), success: vi.fn(), notice: vi.fn() } },
      { provide: ConfirmService, useValue: { confirm } },
    ],
  });
  const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
  const fixture = TestBed.createComponent(TaskProductReleasesComponent);
  const reconnect = () => connect.mock.calls.at(-1)![1];
  return { fixture, sbom, frames, confirm, navigate, connect, reconnect, page: fixture.nativeElement as HTMLElement };
}

type Fixture = ComponentFixture<TaskProductReleasesComponent>;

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

const showOne = (release: ReleaseSummary, answers: Answers = {}, product: Partial<ProductResponse> = {}) =>
  show({ ...answers, products: [buildProduct({ has_published_sbom: !!release.published, ...product, releases: [release] })] });

const publishRequest = (releases: readonly string[], reason: string | null = null): PublishSbomsRequest =>
  ({ releases: [...releases], seen_releases: releases.map((release) => ({ release, evaluation: 'e1' })), reason });

const { clean: textWithoutIcons } = releaseSbomPageTestActions;
const clean = (el: Element | null | undefined) => (el?.textContent ?? '').replace(/\s+/g, ' ').trim();
const rows = (page: HTMLElement) => [...page.querySelectorAll('gr-entry-row')] as HTMLElement[];
const cell = (row: HTMLElement, name: string) => clean(row.querySelector(name === 'badge' ? 'gr-status-badge' : `.entry-row__${name}`));
const cells = (row: HTMLElement) => ['name', 'source', 'status', 'description', 'date', 'date-detail'].map((name) => cell(row, name));
const heading = (row: HTMLElement) => clean(row.querySelector('a'));
const find = <T extends HTMLElement = HTMLButtonElement>(root: ParentNode, label: string) =>
  ([...root.querySelectorAll('button, a')] as T[]).find((el) => clean(el).includes(label) || el.getAttribute('aria-label') === label);
const href = (root: ParentNode, label: string) => decodeURIComponent(find<HTMLAnchorElement>(root, label)?.getAttribute('href') ?? '');
const urlText = (url: unknown) => decodeURIComponent(String(url));
const dialog = () => document.querySelector('.gr-dialog') as HTMLElement | null;
const disabledReason = (label: string) => clean(find(dialog()!, label)!.querySelector('[hidden]')) || null;
const menuItems = () => [...document.querySelectorAll('[role=menuitem]')] as HTMLElement[];
const menuLabel = (item: HTMLElement) => clean(item.querySelector('span:last-child'));
const menuItem = (label: string) => menuItems().find((item) => menuLabel(item) === label);

async function openMenu(fixture: Fixture, label: string) {
  find(fixture.nativeElement, label)!.click();
  await settle(fixture);
  return menuItems().map(menuLabel);
}

async function pick(fixture: Fixture, menu: string, item: string) {
  await openMenu(fixture, menu);
  menuItem(item)!.click();
  await settle(fixture);
}

async function type(fixture: Fixture, id: string, value: string) {
  const input = dialog()!.querySelector(`#${id}`) as HTMLInputElement;
  input.value = value;
  input.dispatchEvent(new Event('input'));
  await settle(fixture);
}

async function press(fixture: Fixture, root: ParentNode, label: string) {
  find(root, label)!.click();
  await settle(fixture);
}

describe('TaskProductReleasesComponent', () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(new Date('2026-12-20T12:00:00'));
  });

  afterEach(() => {
    vi.useRealTimers();
    TestBed.resetTestingModule();
    document.querySelectorAll('.cdk-overlay-container').forEach((el) => el.remove());
  });

  it('v2.5.0 is being built links to the evaluation', async () => {
    const { page } = await show({ products: [buildProduct()], buildingTags: [{ tag: 'v2.5.0', evaluation: 'e9' }] });
    expect(href(page, 'v2.5.0 is being built')).toBe(links.task('acme', 'gateway', 'e9').toString());
  });

  it('lists the next release first', async () => {
    const releases = [nextRelease(), buildReleaseSummary({ published: { ...published, document_version: 2 }, changed_since_published: true })];
    const { page } = await show({ products: [buildProduct({ releases })] });
    expect(rows(page).map(cells)).toEqual([
      ['Next release', 'main, 3f9c1aa', '3 to fixNot published', '', '', ''],
      ['2.4.0', 'v2.4.0', 'Complete', '', 'Published Dec 12', 'SBOM 2 · Changed since'],
    ]);
  });

  it('links each row to its SBOM', async () => {
    const { page } = await show({ products: [buildProduct({ releases: [nextRelease(), buildReleaseSummary()] })] });
    expect(rows(page).map((row) => href(row, heading(row)))).toEqual([
      links.release('acme', 'gateway', 'gateway-id', 'next').toString(),
      links.release('acme', 'gateway', 'gateway-id', 'r1').toString(),
    ]);
  });

  it('names the state in text and counts the releases that need work', async () => {
    const { page } = await show({ products: [buildProduct({ releases: [nextRelease(), buildReleaseSummary()] })] });
    expect([...page.querySelectorAll('gr-entry-row gr-status-badge')].map(clean)).toEqual(['3 to fix', 'Complete']);
    expect(clean(page.querySelector('gr-bordered-row-list header'))).toContain('1 release to fix');
  });

  it('names and counts a release without an open question but with an unknown package as incomplete', async () => {
    const { page } = await show({ products: [buildProduct({ releases: [buildReleaseSummary({ state: incomplete }), buildReleaseSummary({ id: 'r0', version: '2.3.0' }), buildReleaseSummary({ id: 'r2', version: '2.2.0', state: incompleteAfterReaderTimeout })] })] });
    expect([...page.querySelectorAll('gr-entry-row gr-status-badge')].map(clean)).toEqual(['Incomplete', 'Complete', 'Incomplete']);
    expect(clean(page.querySelector('gr-bordered-row-list header'))).toContain('2 releases to fix');
  });

  it('keeps the label of a published incomplete release but does not count it', async () => {
    const { page } = await show({ products: [buildProduct({ releases: [buildReleaseSummary({ state: incomplete, published })] })] });
    expect([...page.querySelectorAll('gr-entry-row gr-status-badge')].map(clean)).toEqual(['Incomplete']);
    expect(clean(page.querySelector('gr-bordered-row-list header'))).not.toContain('to fix');
  });

  it('names the columns once above all products and describes each list with them', async () => {
    const products = [
      buildProduct({ releases: [buildReleaseSummary({ published })] }),
      buildProduct({ id: 'cli-id', name: 'gateway-cli', releases: [buildReleaseSummary({ id: 'r2' })] }),
      buildProduct({ id: 'empty-id', name: 'gateway-docs', releases: [] }),
    ];
    const { page } = await show({ products });
    const headings = page.querySelectorAll('gr-row-list-column-headings');
    expect(headings).toHaveLength(1);
    expect([...headings[0].querySelectorAll('span')].map(clean)).toEqual(['Release', 'Built from', 'Status', 'Details']);
    expect(headings[0].id).toBeTruthy();
    expect([...page.querySelectorAll('[role=list]')].map((list) => list.getAttribute('aria-describedby'))).toEqual([headings[0].id, headings[0].id, null]);
  });

  it('has no heading for the details when no release has any and none at all without a release', async () => {
    const { page } = await showOne(buildReleaseSummary());
    expect([...page.querySelectorAll('gr-row-list-column-headings span')].map(clean)).toEqual(['Release', 'Built from', 'Status']);
    TestBed.resetTestingModule();
    const empty = await show({ products: [buildProduct({ releases: [] })] });
    expect(empty.page.querySelector('gr-row-list-column-headings')).toBeNull();
  });

  it('has one list per product and moves with Tab from the name to the fix button to the menu', async () => {
    const { page } = await showOne(buildReleaseSummary({ uses_older_tag_build: true }));
    expect(page.querySelectorAll('gr-bordered-row-list [role=list]')).toHaveLength(1);
    const [row] = rows(page);
    expect(row.getAttribute('role')).toBe('listitem');
    expect([...row.querySelectorAll('a, button')].map((el) => el.getAttribute('aria-label') ?? textWithoutIcons(el)))
      .toEqual(['2.4.0', 'Use another build', 'Actions for gateway 2.4.0']);
  });

  it.each(releaseStateCases)('shows text and actions of the state: %s', async (_name, { release, product, text, actions }) => {
    const { page } = await showOne(buildReleaseSummary(release), {}, product);
    const [row] = rows(page);
    expect(clean(row)).toContain(text);
    for (const action of actions) expect(find(row, action), action).toBeDefined();
  });

  it('shows 214 of 230 packages while reading', async () => {
    const { page } = await showOne(buildReleaseSummary({ state: { type: 'reading', done: 214, total: 230 } }));
    expect(cells(rows(page)[0]).slice(2, 4)).toEqual(['ReadingNot published', '214 of 230 packages']);
  });

  it('offers Try again after a reading error and Open evaluation when a package was not built', async () => {
    const failed = (failure: Extract<ReleaseState, { type: 'failed' }>['failure'], message: string): ReleaseState => ({ type: 'failed', failure, message });
    const { fixture, page, sbom } = await show({ products: [buildProduct({ releases: [
      buildReleaseSummary({ id: 'broken', version: '2.3.0', state: failed('ReadingError', 'The archive is damaged.') }),
      buildReleaseSummary({ id: 'unbuilt', version: '2.2.0', state: failed('NotBuilt', 'gateway was not built') }),
    ] })] });
    const [broken, unbuilt] = rows(page);
    expect(clean(broken)).toContain('The archive is damaged.');
    await press(fixture, broken, 'Try again');
    expect(sbom.collectRelease).toHaveBeenCalledWith('broken');
    expect(href(unbuilt, 'Open evaluation')).toBe(links.task('acme', 'gateway', 'e1').toString());
    await press(fixture, unbuilt, 'Use another build');
    expect(clean(dialog())).toContain('Use another build');
  });

  it('moves focus to the release when Try again disappears', async () => {
    const { fixture, page, sbom } = await showOne(buildReleaseSummary({ id: 'broken', state: { type: 'failed', failure: 'ReadingError', message: 'The archive is damaged.' } }));
    document.body.appendChild(page);
    onTestFinished(() => page.remove());
    sbom.collectRelease.mockReturnValueOnce(of(buildReleaseSummary({ id: 'broken', state: { type: 'reading', done: 0, total: 1 } })));
    find(page, 'Try again')!.focus();
    await press(fixture, page, 'Try again');
    expect(find(page, 'Try again')).toBeUndefined();
    expect(document.activeElement).toBe(rows(page)[0].querySelector('a'));
  });

  it('moves focus to the release when Use another build disappears with the failure', async () => {
    const unbuilt = buildReleaseSummary({ id: 'unbuilt', state: { type: 'failed', failure: 'NotBuilt', message: 'gateway was not built' } });
    const { fixture, page, sbom } = await showOne(unbuilt);
    const main = document.createElement('main');
    Object.assign(main, { id: 'main-content', tabIndex: -1 });
    main.append(page);
    document.body.append(main);
    onTestFinished(() => main.remove());
    sbom.updateRelease.mockReturnValueOnce(of(buildReleaseSummary({ id: 'unbuilt' })));
    find(page, 'Use another build')!.focus();
    await press(fixture, page, 'Use another build');
    await press(fixture, dialog()!, 'Use this build');
    expect(dialog()).toBeNull();
    expect(find(page, 'Use another build')).toBeUndefined();
    expect(document.activeElement).toBe(rows(page)[0].querySelector('a'));
  });

  it('the next release shows gateway was not built in 3f9c1aa with the link to the product settings and keeps its questions', async () => {
    const { page } = await showOne(nextRelease({ failed_newest_commit: { commit: '3f9c1aa', failure: 'NotBuilt', message: 'gateway was not built' } }));
    const [row] = rows(page);
    expect(cell(row, 'badge')).toBe('3 to fix');
    expect(clean(row)).toContain('gateway was not built in 3f9c1aa');
    expect(href(row, 'Change renamed packages in the product settings')).toBe(links.productSettings('acme', 'gateway', 'gateway-id').toString());
    expect([...row.querySelectorAll('.entry-row__description .mono')].map(clean)).toEqual(['3f9c1aa']);
    TestBed.resetTestingModule();
    const failed = nextRelease({ failed_newest_commit: { commit: '3f9c1aa', failure: 'NotBuilt', message: 'gateway was not built' } });
    const managed = await showOne(failed, {}, { managed: true });
    expect(clean(rows(managed.page)[0])).toContain('Change renamed packages in the configuration of this server.');
    TestBed.resetTestingModule();
    expect(clean(rows((await showOne(failed, { permissions: [] })).page)[0])).not.toContain('Change renamed packages');
    TestBed.resetTestingModule();
    expect(clean(rows((await showOne(failed, { permissions: [] }, { managed: true })).page)[0])).not.toContain('configuration of this server');
  });

  it('3f9c1aa could not be read shows the reason and Try again', async () => {
    const { fixture, page, sbom } = await showOne(nextRelease({ failed_newest_commit: { commit: '3f9c1aa', failure: 'ReadingError', message: 'The archive is damaged.' } }));
    expect(clean(rows(page)[0])).toContain('3f9c1aa could not be read: The archive is damaged.');
    await press(fixture, rows(page)[0], 'Try again');
    expect(sbom.collectRelease).toHaveBeenCalledWith('next');
  });

  it('a product without a release has the only New release button', async () => {
    const { fixture, page } = await show({ products: [buildProduct({ id: 'cli-id', name: 'gateway-cli', releases: [] })] });
    const section = page.querySelector('app-product-releases') as HTMLElement;
    expect(clean(section)).toContain('No release yet');
    expect([...page.querySelectorAll('button')].filter((el) => clean(el).includes('New release'))).toHaveLength(1);
    await press(fixture, section, 'New release');
    expect(clean(dialog()?.querySelector('#release-product'))).toContain('gateway-cli');
  });

  it('No finished build of main yet has no Create release', async () => {
    const { page } = await showOne(nextRelease({ evaluation: null, commit: null, state: { type: 'no_finished_build' } }));
    expect(cells(rows(page)[0])).toEqual(['Next release', 'main', 'WaitingNot published', 'No finished build of main yet', '', '']);
    expect(find(page, 'Actions for the next release of gateway')).toBeUndefined();
  });

  it('No trigger builds main opens a trigger for the branch only with the permission', async () => {
    const release = nextRelease({ evaluation: null, commit: null, state: { type: 'no_finished_build' } });
    const { page } = await showOne(release, {}, { builds_next_release_branch: false });
    expect(clean(rows(page)[0])).toContain('No trigger builds main');
    expect(href(page, 'Add trigger')).toBe(urlText(links.taskTriggerCreate('acme', 'gateway', 'reporter_push', { branches: ['main'], tags: ['!*'] })));
    TestBed.resetTestingModule();
    const polling = await showOne(release, {}, { builds_next_release_branch: false, receives_git_host_events: false });
    expect(href(polling.page, 'Add trigger')).toBe(urlText(links.taskTriggerCreate('acme', 'gateway', 'polling', { branches: ['main'] })));
    TestBed.resetTestingModule();
    const without = await showOne(release, { permissions: ['editProducts'] }, { builds_next_release_branch: false });
    expect(find(without.page, 'Add trigger')).toBeUndefined();
    expect(clean(rows(without.page)[0])).toContain('No trigger builds main. Ask someone who can manage triggers.');
    TestBed.resetTestingModule();
    const managed = await showOne(release, { managed: true }, { builds_next_release_branch: false });
    expect(find(managed.page, 'Add trigger')).toBeUndefined();
    expect(clean(rows(managed.page)[0])).toContain('No trigger builds main. Add it to the configuration of this server.');
    TestBed.resetTestingModule();
    const visitor = await showOne(release, { managed: true, permissions: [] }, { builds_next_release_branch: false });
    expect(clean(rows(visitor.page)[0])).toContain('No trigger builds main. Ask someone who can manage triggers.');
  });

  it('names the missing worker', async () => {
    const { page } = await showOne(buildReleaseSummary({ state: { type: 'waiting', no_worker: true } }));
    expect(cell(rows(page)[0], 'description')).toBe('No connected worker can read SBOM data. Update a worker.');
  });

  it('marks changed since SBOM 2', async () => {
    const { page } = await show({ products: [buildProduct({ releases: [
      buildReleaseSummary({ published: { ...published, document_version: 2 }, changed_since_published: true }),
      buildReleaseSummary({ id: 'r2', version: '2.3.1', published }),
    ] })] });
    expect(rows(page).map((row) => cells(row).slice(4))).toEqual([['Published Dec 12', 'SBOM 2 · Changed since'], ['Published Dec 12', 'SBOM 1']]);
  });

  it('the next release has no Delete release', async () => {
    const { fixture } = await showOne(nextRelease());
    expect(await openMenu(fixture, 'Actions for the next release of gateway')).toEqual(['Create release', 'Read again']);
  });

  it('Create release of the next release opens the dialog with the build shown there', async () => {
    const { fixture } = await showOne(nextRelease({ evaluation: 'e1' }));
    await pick(fixture, 'Actions for the next release of gateway', 'Create release');
    expect(clean(dialog())).toContain('New release');
    expect(clean(dialog()!.querySelector('#release-build'))).toContain('main, 3f9c1aa');
  });

  it('Publish updates lists all changed releases, asks one reason, shows one result each', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    sbom.getChangedReleases.mockReturnValue(of([
      buildReleaseSummary({ id: 'a', version: '2.4.0', published }),
      buildReleaseSummary({ id: 'b', version: '1.0.0', published, state: { type: 'ready', open_questions: 2, open_questions_can_change: false, all_packages_known: true } }),
      buildReleaseSummary({ id: 'c', version: '0.9.0', published }),
    ]));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    expect(sbom.getChangedReleases).toHaveBeenCalledWith('gateway-id');
    const boxes = [...dialog()!.querySelectorAll('gr-checkbox')];
    expect(boxes.map(clean)).toEqual(['2.4.0 Complete', '1.0.0 2 to fix', '0.9.0 Complete']);
    expect(dialog()!.querySelectorAll('textarea')).toHaveLength(1);
    expect(disabledReason('Publish 3 updates')).toBe('Enter a reason');
    await press(fixture, dialog()!, 'Publish 3 updates');
    expect(sbom.publishUpdates).not.toHaveBeenCalled();
    await type(fixture, 'publish-updates-reason', 'Supplier did not answer');
    expect(disabledReason('Publish 3 updates')).toBeNull();
    boxes[2].querySelector('input')!.click();
    await settle(fixture);
    sbom.publishUpdates.mockReturnValue(of([
      { release: 'a', published: buildPublishedSbomVersion({ document_version: 2 }), failure: null },
      { release: 'b', published: null, failure: { code: 'release_still_reading', message: 'Reading is not done.' } },
    ]));
    await press(fixture, dialog()!, 'Publish 2 updates');
    expect(sbom.publishUpdates).toHaveBeenCalledWith('gateway-id', publishRequest(['a', 'b'], 'Supplier did not answer'));
    const results = [...dialog()!.querySelectorAll('li')].map((el) => clean(el).replace(/^(check_circle|error)/, ''));
    expect(results).toEqual(['2.4.0 SBOM 2 published', '1.0.0 Reading is not done.']);
  });

  it('Publish updates leaves out incomplete releases of a product that publishes only complete ones', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }), {}, { publish_only_when_complete: true });
    sbom.getChangedReleases.mockReturnValue(of([
      buildReleaseSummary({ id: 'a', version: '2.4.0', published }),
      buildReleaseSummary({ id: 'b', version: '1.0.0', published, state: { type: 'ready', open_questions: 2, open_questions_can_change: false, all_packages_known: true } }),
      buildReleaseSummary({ id: 'c', version: '0.9.0', published, state: { type: 'reading', done: 1, total: 9 } }),
    ]));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    const boxes = [...dialog()!.querySelectorAll('gr-checkbox input')] as HTMLInputElement[];
    expect(boxes.map(({ checked, disabled }) => [checked, disabled])).toEqual([[true, false], [false, true], [false, true]]);
    expect([...dialog()!.querySelectorAll('gr-checkbox')].map(clean)).toEqual(['2.4.0 Complete', '1.0.0 2 to fix Answer its open questions first', '0.9.0 Reading Not read yet']);
    expect(dialog()!.querySelector('textarea')).toBeNull();
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(sbom.publishUpdates).toHaveBeenCalledWith('gateway-id', publishRequest(['a']));
  });

  it.each([[false, incomplete], [true, incomplete], [false, incompleteAfterReaderTimeout], [true, incompleteAfterReaderTimeout]])('Publish updates knows a release with an unknown package before it sends, only complete ones: %s, %j', async (publish_only_when_complete, state) => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }), {}, { publish_only_when_complete });
    sbom.getChangedReleases.mockReturnValue(of([buildReleaseSummary({ id: 'a', version: '2.4.0', published, state })]));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    const reason = 'At least one store path of this release has no known package';
    expect(clean(dialog()!.querySelector('gr-checkbox'))).toBe(`2.4.0 Incomplete${publish_only_when_complete ? ` ${reason}` : ''}`);
    expect(!!dialog()!.querySelector('textarea')).toBe(!publish_only_when_complete);
    if (publish_only_when_complete) return;
    expect(clean(dialog())).toContain('Reason for the missing data');
    expect(disabledReason('Publish 1 update')).toBe('Enter a reason');
  });

  it('Publish updates leaves out a release with an unread lock file, a reader that timed out does not matter', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }), {}, { publish_only_when_complete: true });
    const state = (has_unread_lock_files: boolean, open_questions: number) => ({ type: 'ready' as const, open_questions, open_questions_can_change: true, has_unread_lock_files, all_packages_known: true });
    sbom.getChangedReleases.mockReturnValue(of([
      buildReleaseSummary({ id: 'a', version: '2.4.0', published, state: state(true, 2) }),
      buildReleaseSummary({ id: 'b', version: '2.3.0', published, state: state(false, 0) }),
    ]));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    const boxes = [...dialog()!.querySelectorAll('gr-checkbox')];
    expect(boxes.map((box) => box.querySelector('input')!.disabled)).toEqual([true, false]);
    expect(clean(boxes[0])).toContain('Lock files not read yet');
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(sbom.publishUpdates).toHaveBeenCalledWith('gateway-id', publishRequest(['b']));
  });

  it.each([[2, ['2.4.0 SBOM 2 published', '2.3.0 SBOM 2 published']], [1, ['2.4.0 SBOM 2 published']]])('Publish updates finds published releases after a lost reply, version of 2.3.0: %i', async (version, results) => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const releases = [buildReleaseSummary({ id: 'a', version: '2.4.0', published }), buildReleaseSummary({ id: 'b', version: '2.3.0', published })];
    sbom.getChangedReleases.mockReturnValueOnce(of(releases)).mockReturnValue(of([]));
    sbom.publishUpdates.mockReturnValueOnce(throwError(() => new ApiError('Connection to the server failed.', 0)));
    sbom.getRelease.mockImplementation((id: string) => of(buildReleaseSummary({ id, published: { ...published, document_version: id === 'a' ? 2 : version } })));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 2 updates');
    expect([...dialog()!.querySelectorAll('li')].map((el) => clean(el).replace('check_circle', ''))).toEqual(results);
    expect(clean(dialog())[version === 2 ? 'match' : 'search'](/Connection to the server failed/)).toEqual(version === 2 ? null : expect.any(Number));
    expect(!!find(dialog()!, 'Publish 1 update')).toBe(version === 1);
    expect(sbom.publishUpdates).toHaveBeenCalledTimes(1);
  });

  it('Publish updates shows a release as published when the next click finds nothing to publish after a lost reply', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const nothingChanged = (release: string) => ({ release, published: null, failure: { code: 'nothing_changed', message: 'Nothing changed since the last SBOM.' } });
    const lost = () => throwError(() => new ApiError('Connection to the server failed.', 0));
    sbom.getChangedReleases.mockReturnValue(of([buildReleaseSummary({ id: 'a', version: '2.4.0', published }), buildReleaseSummary({ id: 'b', version: '2.3.0', published })]));
    sbom.publishUpdates.mockImplementationOnce(lost).mockImplementationOnce(lost).mockReturnValueOnce(of([nothingChanged('a'), nothingChanged('b')]));
    sbom.getRelease.mockImplementation(lost);
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 2 updates');
    await press(fixture, dialog()!, 'Publish 2 updates');
    expect(dialog()!.querySelectorAll('li')).toHaveLength(0);
    sbom.getRelease.mockImplementation((id: string) => of(buildReleaseSummary({ id, published: { ...published, document_version: id === 'a' ? 2 : 1 } })));
    await press(fixture, dialog()!, 'Publish 2 updates');
    expect([...dialog()!.querySelectorAll('li')].map(clean)).toEqual(['check_circle2.4.0 SBOM 2 published', 'error2.3.0 Nothing changed since the last SBOM.']);
  });

  it('Publish updates keeps "nothing changed" of a release without a lost reply', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    sbom.getChangedReleases.mockReturnValue(of([buildReleaseSummary({ id: 'a', version: '2.4.0', published })]));
    sbom.publishUpdates.mockReturnValueOnce(of([{ release: 'a', published: null, failure: { code: 'nothing_changed', message: 'Nothing changed since the last SBOM.' } }]));
    sbom.getRelease.mockImplementation((id: string) => of(buildReleaseSummary({ id, published: { ...published, document_version: 2 } })));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 1 update');
    expect([...dialog()!.querySelectorAll('li')].map(clean)).toEqual(['error2.4.0 Nothing changed since the last SBOM.']);
  });

  it('Publish updates keeps a release published by a lost reply when the list loads again without it', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const releases = Array.from({ length: 21 }, (_, index) => buildReleaseSummary({ id: `r${index}`, version: `1.${index}.0`, published }));
    sbom.getChangedReleases.mockReturnValueOnce(of(releases)).mockReturnValueOnce(of(releases.slice(0, 1)));
    sbom.publishUpdates.mockReturnValueOnce(of(releases.slice(0, 20).map(({ id }, index) => (index
      ? { release: id, published: buildPublishedSbomVersion({ document_version: 2 }), failure: null }
      : { release: id, published: null, failure: { code: 'release_changed_meanwhile', message: 'Load the page again.' } }))));
    sbom.publishUpdates.mockReturnValueOnce(throwError(() => new ApiError('The server did not answer.', 504)));
    sbom.getRelease.mockReturnValueOnce(throwError(() => new ApiError('Offline', 0)));
    sbom.getRelease.mockImplementation((id: string) => of(buildReleaseSummary({ id, published: { ...published, document_version: 2 } })));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 21 updates');
    expect(clean([...dialog()!.querySelectorAll('li')].at(-1))).toBe('check_circle1.20.0 SBOM 2 published');
    expect(find(dialog()!, 'Publish 1 update')).toBeDefined();
  });

  it.each([['release_changed_meanwhile', null], ['nothing_changed', 'Try again']])('Publish updates finds a release published by a lost request after its next try fails with %s', async (code, button) => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const lost = () => throwError(() => new ApiError('Connection to the server failed.', 0));
    const [a, b] = [buildReleaseSummary({ id: 'a', version: '2.4.0', published }), buildReleaseSummary({ id: 'b', version: '2.3.0', published })];
    const refused = (release: string, failureCode: string) => ({ release, published: null, failure: { code: failureCode, message: 'Refused.' } });
    sbom.getChangedReleases.mockReturnValueOnce(of([a, b])).mockReturnValue(of([b]));
    sbom.publishUpdates.mockImplementationOnce(lost).mockReturnValueOnce(of([refused('a', code), refused('b', 'release_changed_meanwhile')]));
    sbom.getRelease.mockImplementation(lost);
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 2 updates');
    const findPublished = () => sbom.getRelease.mockImplementation((id: string) => of(buildReleaseSummary({ id, published: { ...published, document_version: 2 } })));
    if (!button) findPublished();
    await press(fixture, dialog()!, 'Publish 2 updates');
    if (button) {
      findPublished();
      sbom.publishUpdates.mockReturnValueOnce(of([refused('b', 'lock_files_not_read')]));
      await press(fixture, dialog()!, 'Publish 1 update');
      await press(fixture, dialog()!, button);
    }
    expect([...dialog()!.querySelectorAll('li')].map(clean)).toEqual(['check_circle2.4.0 SBOM 2 published']);
    expect(clean(dialog())).not.toContain('2.4.0: Another person');
    expect(find(dialog()!, 'Publish 1 update')).toBeDefined();
  });

  it('Publish updates offers a refused release again without a new dialog', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const release = buildReleaseSummary({ id: 'a', version: '2.4.0', published });
    sbom.getChangedReleases.mockReturnValueOnce(of([release])).mockReturnValueOnce(of([{ ...release, evaluation: 'e2' }]));
    sbom.publishUpdates.mockReturnValueOnce(of([{ release: 'a', published: null, failure: { code: 'lock_files_not_read', message: 'Not read yet.' } }]));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(clean(dialog())).toContain('2.4.0 Not read yet.');
    await press(fixture, dialog()!, 'Try again');
    expect(clean(dialog())).not.toContain('Not read yet.');
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(sbom.publishUpdates.mock.calls[1][1].seen_releases).toEqual([{ release: 'a', evaluation: 'e2' }]);
    expect(find(dialog()!, 'Try again')).toBeUndefined();
  });

  it('Publish updates warns when the tab closes before all releases are sent', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const reply = new Subject<ReleaseSbomResult[]>();
    const closesWithWarning = () => !window.dispatchEvent(new Event('beforeunload', { cancelable: true }));
    sbom.getChangedReleases.mockReturnValue(of([buildReleaseSummary({ id: 'a', published })]));
    sbom.publishUpdates.mockReturnValueOnce(reply);
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    expect(closesWithWarning()).toBe(false);
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(closesWithWarning()).toBe(true);
    reply.next([{ release: 'a', published: buildPublishedSbomVersion({ document_version: 2 }), failure: null }]);
    reply.complete();
    await settle(fixture);
    expect(closesWithWarning()).toBe(false);
  });

  it('Publish updates needs no reason for complete releases and keeps the choice after an error', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    sbom.getChangedReleases.mockReturnValue(of([buildReleaseSummary({ id: 'a', published })]));
    sbom.publishUpdates.mockReturnValue(throwError(() => new ApiError('Choose a manufacturer first.', 409)));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    expect(dialog()!.querySelector('textarea')).toBeNull();
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(sbom.publishUpdates).toHaveBeenCalledWith('gateway-id', publishRequest(['a']));
    expect(clean(dialog())).toContain('Choose a manufacturer first.');
    expect(dialog()!.querySelector('gr-checkbox input')).toHaveProperty('checked', true);
  });

  it('Publish updates loads a release changed meanwhile again and publishes it with one more click', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const toFix = { type: 'ready' as const, open_questions: 2, open_questions_can_change: false, all_packages_known: true };
    sbom.getChangedReleases.mockReturnValueOnce(of([
      buildReleaseSummary({ id: 'a', version: '2.4.0', published, state: toFix }),
      buildReleaseSummary({ id: 'b', version: '2.3.0', published, state: toFix }),
    ])).mockReturnValueOnce(of([buildReleaseSummary({ id: 'b', version: '2.3.0', published, evaluation: 'e2', state: { type: 'ready', open_questions: 5, open_questions_can_change: false, all_packages_known: true } })]));
    sbom.publishUpdates.mockReturnValueOnce(of([
      { release: 'a', published: buildPublishedSbomVersion({ document_version: 2 }), failure: null },
      { release: 'b', published: null, failure: { code: 'release_changed_meanwhile', message: 'Load the page again.' } },
    ]));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await type(fixture, 'publish-updates-reason', 'Supplier did not answer');
    await press(fixture, dialog()!, 'Publish 2 updates');
    expect([...dialog()!.querySelectorAll('li')].map(clean)).toEqual(['check_circle2.4.0 SBOM 2 published']);
    expect([...dialog()!.querySelectorAll('gr-checkbox')].map(clean)).toEqual(['2.3.0 5 to fix']);
    expect(clean(dialog())).toContain('2.3.0: Another person or a newer build changed the release.');
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(sbom.publishUpdates).toHaveBeenLastCalledWith('gateway-id', {
      releases: ['b'], seen_releases: [{ release: 'b', evaluation: 'e2' }], reason: 'Supplier did not answer',
    });
    expect(dialog()!.querySelectorAll('li')).toHaveLength(2);
    expect(find(dialog()!, 'Close')).toBeDefined();
  });

  it('Publish updates asks for a reason when the server counts open questions in a complete release', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    sbom.getChangedReleases.mockReturnValue(of([buildReleaseSummary({ id: 'a', version: '2.4.0', published })]));
    sbom.publishUpdates.mockReturnValueOnce(of([{ release: 'a', published: null, failure: { code: 'publish_reason_required', message: 'Give a reason.' } }]));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(clean(dialog())).toContain('2.4.0: An incomplete SBOM needs a reason.');
    expect(disabledReason('Publish 1 update')).toBe('Enter a reason');
    await type(fixture, 'publish-updates-reason', 'Supplier did not answer');
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(sbom.publishUpdates).toHaveBeenLastCalledWith('gateway-id', publishRequest(['a'], 'Supplier did not answer'));
  });

  it('Publish updates sends 20 releases per request, shows the progress and keeps finished results after an error', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const ids = Array.from({ length: 34 }, (_, index) => `r${index}`);
    sbom.getChangedReleases.mockReturnValue(of(ids.map((id, index) => buildReleaseSummary({ id, version: `1.${index}.0`, published }))));
    const replies = [new Subject<ReleaseSbomResult[]>(), new Subject<ReleaseSbomResult[]>()];
    sbom.publishUpdates.mockReturnValueOnce(replies[0]).mockReturnValueOnce(replies[1]);
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 34 updates');
    expect(sbom.publishUpdates.mock.calls).toEqual([['gateway-id', publishRequest(ids.slice(0, 20))]]);
    expect(clean(dialog()!.querySelector('.progress'))).toBe('0 of 34');
    replies[0].next(ids.slice(0, 20).map((release) => ({ release, published: buildPublishedSbomVersion({ document_version: 2 }), failure: null })));
    replies[0].complete();
    await settle(fixture);
    expect(clean(dialog()!.querySelector('.progress'))).toBe('20 of 34');
    replies[1].error(new ApiError('The server did not answer.', 504));
    await settle(fixture);
    expect(dialog()!.querySelectorAll('li')).toHaveLength(20);
    expect(clean(dialog())).toContain('The server did not answer.');
    await press(fixture, dialog()!, 'Publish 14 updates');
    expect(sbom.publishUpdates.mock.calls[2]).toEqual(['gateway-id', publishRequest(ids.slice(20))]);
    expect(dialog()!.querySelectorAll('li')).toHaveLength(34);
    expect(find(dialog()!, 'Close')).toBeDefined();
  });

  it('Publish updates offers a refused release again although a later request failed', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const ids = Array.from({ length: 34 }, (_, index) => `r${index}`);
    const releases = ids.map((id, index) => buildReleaseSummary({ id, version: `1.${index}.0`, published }));
    const second = new Subject<ReleaseSbomResult[]>();
    sbom.getChangedReleases.mockReturnValueOnce(of(releases)).mockReturnValueOnce(of([buildReleaseSummary({ id: 'r3', version: '1.3.0', published, evaluation: 'e2' }), ...releases.slice(20)]));
    sbom.publishUpdates.mockReturnValueOnce(of(ids.slice(0, 20).map((release) => (release === 'r3'
      ? { release, published: null, failure: { code: 'release_changed_meanwhile', message: 'Load the page again before you publish.' } }
      : { release, published: buildPublishedSbomVersion({ document_version: 2 }), failure: null })))).mockReturnValueOnce(second);
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 34 updates');
    expect(clean(dialog())).toContain('1.3.0 Another person or a newer build changed the release.');
    expect(clean(dialog())).not.toContain('Load the page again');
    second.error(new ApiError('The server did not answer.', 504));
    await settle(fixture);
    expect(clean(dialog())).toContain('The server did not answer.');
    expect(clean(dialog())).toContain('1.3.0: Another person or a newer build changed the release. Publish again');
    expect(dialog()!.querySelectorAll('li')).toHaveLength(19);
    await press(fixture, dialog()!, 'Publish 15 updates');
    expect(sbom.publishUpdates.mock.calls[2][1].seen_releases?.[0]).toEqual({ release: 'r3', evaluation: 'e2' });
  });

  it('Publish updates offers a refused release again although the releases failed to load', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    sbom.getChangedReleases.mockReturnValueOnce(of([buildReleaseSummary({ id: 'a', version: '2.4.0', published })])).mockReturnValueOnce(throwError(() => new ApiError('Offline', 0)));
    sbom.publishUpdates.mockReturnValueOnce(of([{ release: 'a', published: null, failure: { code: 'release_changed_meanwhile', message: 'Load the page again before you publish.' } }]));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Publish 1 update');
    expect(clean(dialog())).toContain('2.4.0: Another person or a newer build changed the release. Publish again');
    expect(clean(dialog())).not.toContain('Load the page again');
    expect(find(dialog()!, 'Publish 1 update')).toBeDefined();
  });

  it('Publish updates lists 8 of 34 releases, publishes all of them and shows the others on request', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    sbom.getChangedReleases.mockReturnValue(of(Array.from({ length: 34 }, (_, index) => buildReleaseSummary({
      id: `r${index}`, version: `1.${index}.0`, published, ...(index === 8 && { state: { type: 'reading', done: 1, total: 9 } as const }),
    }))));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    const boxes = () => [...dialog()!.querySelectorAll<HTMLInputElement>('gr-checkbox input')];
    expect(boxes()).toHaveLength(8);
    expect(find(dialog()!, 'Publish 33 updates')).toBeDefined();
    await press(fixture, dialog()!, 'Show all 34');
    expect(boxes()).toHaveLength(34);
    expect(document.activeElement).toBe(boxes()[9]);
    expect(find(dialog()!, 'Show all 34')).toBeUndefined();
  });

  it('Publish updates moves the focus to the first usable release when Show all adds only unusable ones', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    sbom.getChangedReleases.mockReturnValue(of(Array.from({ length: 12 }, (_, index) => buildReleaseSummary({
      id: `r${index}`, version: `1.${index}.0`, published, ...(index > 7 && { state: { type: 'reading', done: 1, total: 9 } as const }),
    }))));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Show all 12');
    expect(document.activeElement).toBe(dialog()!.querySelector('gr-checkbox input'));
  });

  it('Publish updates moves the focus to the list when Show all finds no usable release', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    sbom.getChangedReleases.mockReturnValue(of(Array.from({ length: 12 }, (_, index) => buildReleaseSummary({
      id: `r${index}`, version: `1.${index}.0`, published, state: { type: 'reading', done: 1, total: 9 },
    }))));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    await press(fixture, dialog()!, 'Show all 12');
    expect(document.activeElement).toBe(dialog()!.querySelector('[aria-label="Changed releases"]'));
  });

  it('Publish updates says when nothing changed', async () => {
    const { fixture } = await showOne(buildReleaseSummary({ published }));
    await pick(fixture, 'Actions for gateway', 'Publish updates');
    expect(clean(dialog())).toContain('All published SBOMs are up to date');
    expect(find(dialog()!, 'Publish')).toBeUndefined();
  });

  it('Hide from customer page asks for a reason, Show again removes it', async () => {
    const { fixture, sbom, page } = await showOne(buildReleaseSummary({ published }));
    sbom.setUnlistedReason.mockReturnValue(of(buildReleaseSummary({ published, unlisted_reason: 'Wrong build' })));
    await pick(fixture, 'Actions for gateway 2.4.0', 'Hide from customer page');
    expect(disabledReason('Hide')).toBe('Enter a reason');
    await press(fixture, dialog()!, 'Hide');
    expect(sbom.setUnlistedReason).not.toHaveBeenCalled();
    await type(fixture, 'hide-release-reason', ' Wrong build ');
    await press(fixture, dialog()!, 'Hide');
    expect(sbom.setUnlistedReason).toHaveBeenCalledWith('r1', 'Wrong build');
    expect(dialog()).toBeNull();
    expect(clean(rows(page)[0])).toContain('Hidden from customer page: Wrong build');
    await pick(fixture, 'Actions for gateway 2.4.0', 'Show again');
    expect(sbom.setUnlistedReason).toHaveBeenLastCalledWith('r1', null);
  });

  it('Hide from customer page is offered only after the first publishing', async () => {
    const { fixture } = await showOne(buildReleaseSummary());
    expect(await openMenu(fixture, 'Actions for gateway 2.4.0')).toEqual(['Read again', 'Change version', 'Use another build', 'Delete release']);
  });

  it('Use another build shows the packages and is missing on the next release', async () => {
    const { fixture, sbom } = await show({ products: [buildProduct({ releases: [nextRelease(), buildReleaseSummary()] })] });
    expect(await openMenu(fixture, 'Actions for the next release of gateway')).not.toContain('Use another build');
    document.body.click();
    await settle(fixture);
    await pick(fixture, 'Actions for gateway 2.4.0', 'Use another build');
    expect([...dialog()!.querySelectorAll('.package-name')].map(clean)).toEqual(['gateway', 'gateway-cli']);
    expect(dialog()!.querySelector('textarea')).toBeNull();
    await press(fixture, dialog()!, 'Use this build');
    expect(sbom.updateRelease).toHaveBeenCalledWith('r1', { evaluation: 'e2', packages: ['packages.x86_64-linux.gateway'] });
  });

  it('Use another build asks for a reason, says after publishing that changed software needs a new version', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    await pick(fixture, 'Actions for gateway 2.4.0', 'Use another build');
    expect(clean(dialog())).toContain('Changed software needs a new version');
    expect(disabledReason('Use this build')).toBe('Enter a reason');
    await press(fixture, dialog()!, 'Use this build');
    expect(sbom.updateRelease).not.toHaveBeenCalled();
    await type(fixture, 'another-build-reason', 'The wrong build was selected');
    sbom.updateRelease.mockReturnValueOnce(throwError(() => new ApiError('This build was deleted.', 409)));
    await press(fixture, dialog()!, 'Use this build');
    expect(clean(dialog())).toContain('This build was deleted.');
    expect(sbom.updateRelease).toHaveBeenCalledWith('r1', { evaluation: 'e2', packages: ['packages.x86_64-linux.gateway'], reason: 'The wrong build was selected' });
    await press(fixture, dialog()!, 'Create release');
    expect(clean(dialog())).toContain('New release');
  });

  it('Use another build shows the reason field together with the builds, so that the build is focused first', async () => {
    const visible = vi.spyOn(InteractivityChecker.prototype, 'isVisible').mockReturnValue(true);
    onTestFinished(() => visible.mockRestore());
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    const evaluations = new Subject<ReturnType<typeof buildReleaseEvaluation>[]>();
    sbom.listFinishedReleaseReadyEvaluations.mockReturnValue(evaluations);
    await pick(fixture, 'Actions for gateway 2.4.0', 'Use another build');
    expect(dialog()!.querySelector('textarea')).toBeNull();
    evaluations.next([buildReleaseEvaluation('e1')]);
    await settle(fixture);
    expect(document.activeElement).toBe(dialog()!.querySelector('#release-build'));
    expect(dialog()!.querySelector('textarea')).not.toBeNull();
  });

  it('The tag was built again offers Use another build', async () => {
    const { fixture, page } = await showOne(buildReleaseSummary({ published, uses_older_tag_build: true }));
    expect(clean(rows(page)[0])).toContain('The tag was built again');
    await press(fixture, rows(page)[0], 'Use another build');
    expect(clean(dialog()!.querySelector('#release-build'))).toContain('v2.4.0');
  });

  it('Change version before the first publishing', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary());
    await pick(fixture, 'Actions for gateway 2.4.0', 'Change version');
    await type(fixture, 'changed-version', '2.4 beta');
    expect(clean(dialog())).toContain('Use letters, digits and . _ + ~ -');
    expect(disabledReason('Change version')).toBe('Fix the version');
    await type(fixture, 'changed-version', ' ');
    expect(disabledReason('Change version')).toBe('Enter a version');
    await press(fixture, dialog()!, 'Change version');
    expect(sbom.updateRelease).not.toHaveBeenCalled();
    await type(fixture, 'changed-version', '2.4.1');
    sbom.updateRelease.mockReturnValueOnce(throwError(() => new ApiError('2.4.1 exists already.', 409, undefined, undefined, 'other')));
    await press(fixture, dialog()!, 'Change version');
    expect(href(dialog()!, 'Open 2.4.1')).toBe(links.release('acme', 'gateway', 'gateway-id', 'other').toString());
    await type(fixture, 'changed-version', '2.4.2');
    await press(fixture, dialog()!, 'Change version');
    expect(sbom.updateRelease).toHaveBeenLastCalledWith('r1', { version: '2.4.2' });
    expect(dialog()).toBeNull();
  });

  it('a published release keeps its version', async () => {
    const { fixture } = await showOne(buildReleaseSummary({ published }));
    expect(await openMenu(fixture, 'Actions for gateway 2.4.0')).toEqual(['Read again', 'Use another build', 'Hide from customer page', 'Delete release']);
  });

  it('Read again, also for a published release', async () => {
    const { fixture, sbom, page } = await showOne(buildReleaseSummary({ published }));
    sbom.collectRelease.mockReturnValue(of(buildReleaseSummary({ published, state: { type: 'waiting', no_worker: false } })));
    await pick(fixture, 'Actions for gateway 2.4.0', 'Read again');
    expect(sbom.collectRelease).toHaveBeenCalledWith('r1');
    expect(cells(rows(page)[0]).slice(2, 4)).toEqual(['Queued', 'Waiting for a worker']);
  });

  it('Try again changes nothing on a page that was left', async () => {
    const { fixture, page, sbom } = await showOne(nextRelease({ state: { type: 'failed', failure: 'ReadingError', message: 'The archive is damaged.' } }));
    const answer = new Subject<ReleaseSummary>();
    sbom.collectRelease.mockReturnValue(answer);
    await press(fixture, page, 'Try again');
    const warnings = vi.spyOn(console, 'warn').mockReturnValue();
    fixture.destroy();
    answer.next(buildReleaseSummary());
    expect(warnings).not.toHaveBeenCalled();
  });

  it('Read again on a product reads all its releases', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary());
    await pick(fixture, 'Actions for gateway', 'Read again');
    expect(sbom.collectProduct).toHaveBeenCalledWith('gateway-id');
  });

  it('Delete product is disabled with a published SBOM and asks otherwise', async () => {
    const blocked = await showOne(buildReleaseSummary({ published }));
    await openMenu(blocked.fixture, 'Actions for gateway');
    expect(clean(menuItem('Delete product')?.parentElement)).toContain('Published SBOMs must be kept');
    TestBed.resetTestingModule();
    document.querySelectorAll('.cdk-overlay-container').forEach((el) => el.remove());
    const { fixture, sbom, confirm } = await showOne(buildReleaseSummary());
    await pick(fixture, 'Actions for gateway', 'Delete product');
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ target: 'gateway', isIrreversible: true }));
    expect(sbom.deleteProduct).toHaveBeenCalledWith('acme', 'gateway', 'gateway-id');
  });

  it('an older release with a published SBOM offers Publish updates and keeps the product', async () => {
    const { fixture } = await showOne(buildReleaseSummary(), {}, { has_published_sbom: true, more_releases: true });
    await openMenu(fixture, 'Actions for gateway');
    expect(menuItem('Publish updates')).toBeDefined();
    expect(clean(menuItem('Delete product')?.parentElement)).toContain('Published SBOMs must be kept');
  });

  it('Show older loads the next 10', async () => {
    const numbered = (minor: number, fields: Partial<ReleaseSummary> = {}) => buildReleaseSummary({ id: `r${minor}`, version: `1.${minor}.0`, ...fields });
    const newest = Array.from({ length: 10 }, (_, index) => numbered(40 - index));
    const needsWork = numbered(12, { state: { type: 'ready', open_questions: 2, open_questions_can_change: false, all_packages_known: true } });
    const { fixture, sbom, page } = await show({ products: [buildProduct({ releases: [nextRelease(), ...newest, needsWork], more_releases: true })] });
    sbom.getOlderReleases.mockReturnValue(of({ releases: Array.from({ length: 30 }, (_, index) => numbered(30 - index)), more_releases: false }));
    expect(rows(page).map(heading).slice(-2)).toEqual(['1.31.0', '1.12.0']);
    await press(fixture, page, 'Show older');
    expect(sbom.getOlderReleases).toHaveBeenCalledWith('gateway-id', 'r31');
    expect(rows(page).map(heading).slice(11)).toEqual([...Array.from({ length: 10 }, (_, index) => `1.${30 - index}.0`), '1.12.0']);
    await press(fixture, page, 'Show older');
    await press(fixture, page, 'Show older');
    expect(sbom.getOlderReleases).toHaveBeenCalledTimes(1);
    expect(rows(page)).toHaveLength(41);
    expect(find(page, 'Show older')).toBeUndefined();
  });

  it('keeps older releases on screen after a live reload', async () => {
    const newest = Array.from({ length: 10 }, (_, index) => buildReleaseSummary({ id: `r${index}`, version: `2.${20 - index}.0` }));
    const { fixture, sbom, page, frames } = await show({ products: [buildProduct({ releases: newest, more_releases: true })] });
    sbom.getOlderReleases.mockReturnValue(of({ releases: [buildReleaseSummary({ id: 'old', version: '1.0.0' })], more_releases: false }));
    await press(fixture, page, 'Show older');
    frames.next({ event: 'evaluation.completed', at: '', content: {} });
    await settle(fixture, 600);
    expect(sbom.getTaskProducts).toHaveBeenCalledTimes(2);
    expect(heading(rows(page).at(-1)!)).toBe('1.0.0');
  });

  it('Show older of two products loads both, also during a reload of the first', async () => {
    const release = (id: string) => buildReleaseSummary({ id, version: `1.0.0-${id}` });
    const products = ['cli', 'gateway'].map((name) => buildProduct({ id: `${name}-id`, name, releases: [release(name)], more_releases: true }));
    const { fixture, sbom, page, frames } = await show({ products });
    const answers = new Map([['cli-id', new Subject<ProductReleasesResponse>()], ['gateway-id', new Subject<ProductReleasesResponse>()]]);
    sbom.getOlderReleases.mockImplementation((product) => answers.get(product)!);
    const older = () => [...page.querySelectorAll('button')].filter((button) => textWithoutIcons(button) === 'Show older');
    const arrive = async (product: string) => {
      const answer = answers.get(`${product}-id`)!;
      answers.set(`${product}-id`, new Subject());
      answer.next({ releases: [release(`${product}-old`)], more_releases: false });
      answer.complete();
      await settle(fixture);
    };
    older()[0].click();
    older()[1].click();
    await settle(fixture);
    expect(sbom.getOlderReleases.mock.calls.map(([product]) => product)).toEqual(['cli-id', 'gateway-id']);
    await arrive('cli');
    frames.next({ event: 'evaluation.completed', at: '', content: {} });
    await settle(fixture, 600);
    await arrive('gateway');
    await arrive('cli');
    expect(rows(page).map(heading)).toEqual(['1.0.0-cli', '1.0.0-cli-old', '1.0.0-gateway', '1.0.0-gateway-old']);
  });

  it('deletes an unpublished release after a confirmation', async () => {
    const { fixture, sbom, confirm, page } = await showOne(buildReleaseSummary());
    sbom.getTaskProducts.mockReturnValue(new Subject<TaskProductsResponse>());
    await pick(fixture, 'Actions for gateway 2.4.0', 'Delete release');
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ target: 'gateway 2.4.0' }));
    expect(sbom.deleteRelease).toHaveBeenCalledWith('r1');
    expect(rows(page)).toHaveLength(0);
  });

  it('moves focus to the release that takes the place of the deleted one, else to the page heading', async () => {
    const { fixture, sbom, page } = await show({ products: [buildProduct({ releases: [buildReleaseSummary(), buildReleaseSummary({ id: 'r2', version: '2.3.0' })] })] });
    document.body.appendChild(page);
    onTestFinished(() => page.remove());
    sbom.getTaskProducts.mockReturnValue(new Subject<TaskProductsResponse>());
    await pick(fixture, 'Actions for gateway 2.4.0', 'Delete release');
    expect(document.activeElement).toBe(find(page, 'Actions for gateway 2.3.0'));
    await pick(fixture, 'Actions for gateway 2.3.0', 'Delete release');
    expect(document.activeElement).toBe(page.querySelector('h1'));
  });

  it('a published release cannot be deleted', async () => {
    const { fixture, sbom } = await showOne(buildReleaseSummary({ published }));
    await openMenu(fixture, 'Actions for gateway 2.4.0');
    const item = menuItem('Delete release')!;
    expect(clean(item.parentElement)).toContain('Published SBOMs must be kept');
    item.click();
    expect(sbom.deleteRelease).not.toHaveBeenCalled();
  });

  it('empty state has one button, none without editProducts', async () => {
    const { fixture, page } = await show();
    const buttons = [...page.querySelectorAll('button, a')].filter((el) => clean(el).includes('New release'));
    expect(buttons).toHaveLength(1);
    await press(fixture, page, 'New release');
    expect(clean(dialog())).toContain('New release');
    TestBed.resetTestingModule();
    const reader = await show({ permissions: [] });
    expect(clean(reader.page)).toContain('No release yet');
    expect(find(reader.page, 'New release')).toBeUndefined();
  });

  it('menus are hidden without editProducts', async () => {
    const { page } = await showOne(buildReleaseSummary({ uses_older_tag_build: true }), { permissions: [] });
    expect(page.querySelector('gr-menu-button button')).toBeNull();
    expect(find(page, 'New release')).toBeUndefined();
    expect(find(page, 'Use another build')).toBeUndefined();
    expect(href(page, 'Settings')).toBe(links.productSettings('acme', 'gateway', 'gateway-id').toString());
  });

  it('a managed task keeps the releases usable', async () => {
    const { fixture, page } = await showOne(buildReleaseSummary(), { managed: true }, { managed: true });
    expect(find(page, 'New release')).toBeDefined();
    expect(await openMenu(fixture, 'Actions for gateway 2.4.0')).toContain('Read again');
    document.body.click();
    await settle(fixture);
    await openMenu(fixture, 'Actions for gateway');
    expect(clean(menuItem('Delete product')?.parentElement)).toContain('Managed by configuration');
  });

  it('shows the error of the server and loads again', async () => {
    const context = setup({ products: [buildProduct({ releases: [buildReleaseSummary()] })] });
    context.sbom.getTaskProducts.mockReturnValueOnce(throwError(() => new ApiError('Database is down', 500)));
    await settle(context.fixture);
    expect(clean(context.page)).toContain('Failed to load releases');
    await press(context.fixture, context.page, 'Try Again');
    expect(rows(context.page)).toHaveLength(1);
  });

  it('reloads a known release on a live event and everything for an unknown one', async () => {
    const { fixture, sbom, frames, page } = await showOne(buildReleaseSummary({ state: { type: 'reading', done: 1, total: 9 } }));
    sbom.getRelease.mockReturnValue(of(buildReleaseSummary({ state: { type: 'reading', done: 9, total: 9 } })));
    frames.next({ event: 'release.state_changed', at: '', content: { release: 'r1' } });
    frames.next({ event: 'release.state_changed', at: '', content: { release: 'r1' } });
    await settle(fixture, 400);
    expect(sbom.getRelease).toHaveBeenCalledTimes(1);
    expect(cell(rows(page)[0], 'description')).toBe('9 of 9 packages');
    expect(sbom.getTaskProducts).toHaveBeenCalledTimes(1);
    frames.next({ event: 'release.state_changed', at: '', content: { release: 'new' } });
    await settle(fixture, 600);
    expect(sbom.getTaskProducts).toHaveBeenCalledTimes(2);
  });

  it('a late answer never replaces a newer one', async () => {
    const { fixture, sbom, frames, page } = await showOne(buildReleaseSummary({ state: { type: 'reading', done: 1, total: 9 } }));
    const slow = new Subject<TaskProductsResponse>();
    sbom.getTaskProducts.mockReturnValue(slow);
    frames.next({ event: 'evaluation.completed', at: '', content: {} });
    await settle(fixture, 600);
    sbom.getRelease.mockReturnValue(of(buildReleaseSummary()));
    frames.next({ event: 'release.state_changed', at: '', content: { release: 'r1' } });
    await settle(fixture, 400);
    slow.next(buildAnswer({ products: [buildProduct({ releases: [buildReleaseSummary({ state: { type: 'reading', done: 2, total: 9 } })] })] }));
    slow.complete();
    await settle(fixture);
    expect(cell(rows(page)[0], 'badge')).toBe('Complete');
  });

  it('reloads after the live connection opens again', async () => {
    const { fixture, sbom, reconnect } = await showOne(buildReleaseSummary());
    reconnect()(true);
    reconnect()(false);
    reconnect()(true);
    await settle(fixture, 600);
    expect(sbom.getTaskProducts).toHaveBeenCalledTimes(2);
  });

  it('says when the server closed the live connection', async () => {
    const { fixture, frames, page, connect } = await showOne(buildReleaseSummary());
    frames.complete();
    await settle(fixture);
    expect(page.querySelector('gr-updates-stopped-warning')).not.toBeNull();
    await press(fixture, page.querySelector('gr-updates-stopped-warning')!, 'Retry');
    expect(connect).toHaveBeenCalledTimes(2);
  });
});
