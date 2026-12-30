/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { type ComponentFixture, TestBed } from '@angular/core/testing';
import { ActivatedRoute, Router, convertToParamMap, provideRouter } from '@angular/router';
import { EMPTY, NEVER, Observable, Subject, of, throwError } from 'rxjs';
import type {
  AnswersRequest, LicenseLookupAnswer, LockFileParser, LockFilePreview, ManufacturerResponse, OpenQuestion, PackageRow, ProductResponse, PublishSbomRequest, ReleaseSbomResponse, ReleaseState, ReleaseSummary,
  SaveAnswersResponse, TextLockReadSettings, UndoAnswersRequest,
} from '@core/models';
import { ApiError } from '@core/services/api.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { EvaluationsService } from '@core/services/evaluations.service';
import { type LiveEvent, LiveService } from '@core/services/live.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { TasksService } from '@core/services/tasks.service';
import { ConfirmService } from '@shared/confirm';
import { buildProduct, buildReleaseSummary } from '@shared/releases/release.testing';
import { provideDelayedLicenseLists } from '@shared/spdx-license-search-box/license-lists-loader.testing';
import { releaseSbomPageTestActions } from './release-sbom-page-actions.testing';
import { releaseStateCases } from '../release-states.testing';
import { ReleaseSbomPageComponent } from './release-sbom-page.component';
import { buildDefaultSavedAnswerGroup, buildOpenQuestion, buildPackageDetails, buildPackageRow, buildPublishedSbomVersion, buildSaveAnswersReply, buildSbomPage, mockPhoneWidth } from './sbom-page.testing';
import { getRowHeight } from './visible-row-range';

const rowHeight = getRowHeight();
const mit = { value: 'MIT', found_in: 'LICENSE', confidence: 0.99, invalid_spdx_expression: false };
const ring = buildOpenQuestion({ package: 'ring@0.17.8', suggestions: [mit] });
const hyper = buildOpenQuestion({ package: 'hyper@1.4.0', suggestions: [{ value: 'Apache-2.0', found_in: 'LICENSE', confidence: 0.9, invalid_spdx_expression: false }] });
const zlib = buildOpenQuestion({ package: 'zlib@1.3' });
const firstFile = buildOpenQuestion({ package: 'gateway@2.4.0', kind: { type: 'unknown_lock_file' }, field: 'contents', question: 'lock-file:a.lock', file: 'a.lock' });
const secondFile = { ...firstFile, question: 'lock-file:deps/b.lock', file: 'deps/b.lock' };
const rows = ['gateway@2.4.0', 'ring@0.17.8', 'hyper@1.4.0', 'zlib@1.3'].map((id) => buildPackageRow(id));

interface Answers {
  questions?: OpenQuestion[];
  state?: ReleaseState;
  product?: Partial<ProductResponse>;
  release?: Partial<ReleaseSummary>;
  permissions?: string[];
  managed?: boolean;
  readers?: LockFileParser[];
  getReleaseSbom?: () => Observable<ReleaseSbomResponse>;
}

const columns: TextLockReadSettings = { separator: 'whitespace', columns: ['name', 'version'] };
const buildPreview = (settings?: TextLockReadSettings | null): LockFilePreview => {
  const isReversed = settings?.columns[0] === 'version';
  return { lines: ['zlib 1.3'], packages: [], package_count: isReversed ? 1 : 214, unread_lines: isReversed ? [1] : [], error: null, guess: columns };
};

function savedPage(questions: OpenQuestion[], packages: PackageRow[] = [], group = 'g1', key = 'k2'): SaveAnswersResponse {
  return buildSaveAnswersReply({ questions, packages, change_key: key }, group);
}

function setup(answers: Answers = {}) {
  const questions = answers.questions ?? [ring, hyper, zlib];
  const state = answers.state ?? { type: 'ready', open_questions: questions.length, open_questions_can_change: false, all_packages_known: true };
  const release = buildReleaseSummary({ id: 'r1', version: '2.4.0', state, ...answers.release });
  const product = buildProduct({ id: 'p1', name: 'gateway', ...answers.product, releases: [release] });
  const frames = new Subject<LiveEvent>();
  const api = {
    getTaskProducts: vi.fn(() => of({ products: [product], building_tags: [] })),
    getRelease: vi.fn(() => of(release)),
    getReleaseSbom: vi.fn(answers.getReleaseSbom ?? (() => of(buildSbomPage({ state, questions, packages: rows })))),
    getReleasePackage: vi.fn((_release: string, id: string) =>
      of(buildPackageDetails(id))),
    getManufacturer: vi.fn((): Observable<ManufacturerResponse> => of({ name: 'Acme GmbH', managed: false })),
    getCustomLicenses: vi.fn(() => of([])),
    getLockFileParsers: vi.fn(() => of(answers.readers ?? [])),
    createLockFileParser: vi.fn(() => of({ id: 'p7' })),
    deleteLockFileParser: vi.fn(() => of(undefined)),
    saveManufacturer: vi.fn((_project: string, changes: object) => of({ managed: false, ...changes })),
    saveAnswers: vi.fn((_release: string, _answers: AnswersRequest): Observable<SaveAnswersResponse> => of(savedPage([hyper, zlib]))),
    undoAnswers: vi.fn((_release: string, _group: string, _seen: UndoAnswersRequest) => of(savedPage(questions, [], 'g9', 'k9'))),
    lookUpLicenses: vi.fn((_release: string, _packages: readonly string[]) => of([{ package: 'zlib@1.3', license: 'Zlib', creator: 'madler <https://github.com/madler>', creator_repository: 'github.com/madler/zlib', retryable: false }, { package: 'libfoo@1', license: null, retryable: false }] as LicenseLookupAnswer[])),
    collectRelease: vi.fn(() => of(release)),
    previewLockFile: vi.fn((_release: string, { settings }: { settings?: TextLockReadSettings | null }) => of(buildPreview(settings))),
    loadAllEntryPoints: vi.fn(() => of([])),
    listAnswerGroupsBefore: vi.fn(() => of([buildDefaultSavedAnswerGroup()])),
    listPublishedSbomVersions: vi.fn(() => of([buildPublishedSbomVersion()])),
    listProductPublishedSboms: vi.fn(() => of([])),
    publishReleaseSbom: vi.fn((_release: string, _request: PublishSbomRequest) => of(buildPublishedSbomVersion())),
  };
  const permissions = answers.permissions ?? ['editProducts', 'manageTriggers'];
  const task = { name: 'gateway', display_name: 'Gateway', permissions, managed: answers.managed ?? false, role: 'Admin' };
  const paramMap = convertToParamMap({ project: 'acme', task: 'gateway', product: 'p1', release: 'r1' });
  const notify = { failure: vi.fn(), success: vi.fn(), notice: vi.fn(), noticeWithUndo: vi.fn((_summary: string, _undo: () => void) => undefined), successWithUndo: vi.fn((_summary: string, _undo: () => void) => undefined) };
  const connect = vi.fn((_path: string, _changed: (open: boolean) => void) => frames.asObservable());
  const confirm = vi.fn(() => EMPTY);
  TestBed.configureTestingModule({
    imports: [ReleaseSbomPageComponent],
    providers: [
      provideRouter([]),
      { provide: ActivatedRoute, useValue: { snapshot: { paramMap, data: {} }, parent: { data: of({ taskAccess: { task } }) } } },
      { provide: BreadcrumbsService, useValue: { task: vi.fn(() => []) } },
      { provide: SbomApiService, useValue: api },
      { provide: LiveService, useValue: { connect } },
      { provide: EvaluationsService, useValue: {} },
      { provide: TasksService, useValue: { getTaskInfo: vi.fn(() => of(task)), getEvaluationsByIds: vi.fn(() => of([])) } },
      { provide: NotifyService, useValue: notify },
      { provide: ConfirmService, useValue: { confirm, pending: signal(null) } },
    ],
  });
  const fixture = TestBed.createComponent(ReleaseSbomPageComponent);
  document.body.appendChild(fixture.nativeElement);
  return { fixture, api, frames, notify, confirm, page: fixture.nativeElement as HTMLElement };
}

async function settle(fixture: ComponentFixture<unknown>, milliseconds = 0) {
  for (let round = 0; round < 3; round++) {
    fixture.detectChanges();
    await new Promise((resolve) => setTimeout(resolve, round ? 0 : milliseconds));
  }
  fixture.detectChanges();
}

const wait = () => new Promise((resolve) => setTimeout(resolve));

async function show(answers: Answers = {}) {
  const context = setup(answers);
  await settle(context.fixture);
  return context;
}

const clean = (element: Element | null | undefined) => (element?.textContent ?? '').replace(/\s+/g, ' ').trim();
const heading = (page: ParentNode) => clean(page.querySelector('app-package-question-step h2'));
const rowNames = (page: ParentNode) => [...page.querySelectorAll('app-open-question-list li')].map((row) => clean(row.querySelector('.name')));
const find = <T extends HTMLElement = HTMLButtonElement>(root: ParentNode, label: string) =>
  ([...root.querySelectorAll('button, a')] as T[]).find((element) => textWithoutIcons(element) === label || element.getAttribute('aria-label') === label);
const { clean: textWithoutIcons, find: findByText, press: pressByVisibleText, typeLicense } = releaseSbomPageTestActions;
const dialog = () => document.querySelector('.gr-dialog') as HTMLElement | null;
const check = (root: ParentNode, label: string) =>
  [...root.querySelectorAll<HTMLInputElement>('input[type=checkbox]')].find((box) => box.getAttribute('aria-label') === label || clean(box.closest('gr-checkbox, label')).startsWith(label));

async function press(fixture: ComponentFixture<unknown>, root: ParentNode, label: string) {
  const button = find(root, label);
  if (!button) throw new Error(`No button "${label}" in: ${clean(root as Element)}`);
  button.click();
  await settle(fixture);
}

async function type(fixture: ComponentFixture<unknown>, selector: string, text: string) {
  const field = document.body.querySelector<HTMLInputElement>(selector);
  if (!field) throw new Error(`No field "${selector}"`);
  field.value = text;
  field.dispatchEvent(new Event('input'));
  await settle(fixture);
}

async function choose(fixture: ComponentFixture<unknown>, choice: string) {
  const option = (fixture.nativeElement as HTMLElement).querySelector<HTMLInputElement>(`input[value="${choice}"]`);
  if (!option) throw new Error(`No choice "${choice}"`);
  option.click();
  await settle(fixture);
}

async function clickReleaseMenuEntry(fixture: ComponentFixture<unknown>, page: ParentNode, label: string) {
  await press(fixture, page, 'Actions for gateway 2.4.0');
  await pressByVisibleText(fixture, document, label);
}

async function openRow(fixture: ComponentFixture<unknown>, index: number) {
  (fixture.nativeElement as HTMLElement).querySelectorAll<HTMLButtonElement>('app-open-question-list li button')[index].click();
  await settle(fixture);
}

const releaseEvent: LiveEvent = { event: 'release.state_changed', at: '2026-12-12T10:00:00', content: { release: 'r1' } };
const typedLicense = (page: ParentNode) => page.querySelector<HTMLInputElement>('app-spdx-license-search-box input')?.value;

describe('ReleaseSbomPageComponent', () => {
  afterEach(() => {
    sessionStorage.clear();
    document.querySelectorAll('.cdk-overlay-container').forEach((element) => (element.innerHTML = ''));
    document.querySelectorAll('app-release-sbom-page').forEach((element) => element.remove());
  });

  it('names the user or the API key that created the release', async () => {
    for (const [release, expected] of [
      [{ created_by: 'builder' }, 'Created by builder'],
      [{ created_by_key: 'release-ci' }, 'Created by release-ci'],
      [{}, ''],
    ] as const) {
      const { page } = await show({ release });
      expect(clean(page.querySelector('.page-layout__subtitle'))).toBe(expected);
      TestBed.resetTestingModule();
    }
  });

  it('shows title, totals and the first question', async () => {
    const { page } = await show();
    expect(clean(page.querySelector('h1'))).toBe('SBOM of gateway 2.4.0');
    expect(clean(page.querySelector('h1 + * gr-status-badge, gr-status-badge[slot=after-title]'))).toBe('3 to fix');
    expect(clean(page)).toContain('Licenses');
    expect(heading(page)).toBe('License of ring');
    expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
  });

  it('packages with unknown dependencies are counted beside the status, a click lists them', async () => {
    const packages = rows.map((row, index) => ({ ...row, dependencies_unknown: index > 1 }));
    const { fixture, page } = await show({ questions: [], getReleaseSbom: () => of(buildSbomPage({ questions: [], packages })) });
    await press(fixture, page, '2 packages with unknown dependencies');
    expect([...page.querySelectorAll('app-all-packages [role=treeitem] .name')].map(clean)).toEqual(['hyper', 'zlib']);
    expect(clean(page.querySelector('app-package-values h2'))).toBe('hyper 1.4.0');
  });

  it('the publish dialog counts packages without CPE and registry address and lists them in All packages', async () => {
    const packages = rows.map((row, index) => ({ ...row, lacks_cpe_and_registry: index > 1 }));
    const { fixture, page } = await show({ questions: [], getReleaseSbom: () => of(buildSbomPage({ packages })) });
    await press(fixture, page, 'Publish');
    expect(clean(dialog())).toContain('Missing for 2 packages');
    await press(fixture, dialog()!, 'Show packages');
    expect(dialog()).toBeNull();
    expect([...page.querySelectorAll('app-all-packages [role=treeitem] .name')].map(clean)).toEqual(['hyper', 'zlib']);
  });

  it.each([
    ['packages with unknown dependencies', { dependencies_unknown: true }, 'Nothing to fix', 'All questions are answered.'],
    ['known dependencies only', {}, 'Nothing is missing', 'The SBOM is complete.'],
  ])('the message without an open question fits a release with %s', async (_name, fields, title, message) => {
    const packages = [rows[0], { ...rows[1], ...fields }];
    const { fixture, page } = await show({ questions: [], getReleaseSbom: () => of(buildSbomPage({ packages })) });
    await press(fixture, page, 'To fix');
    expect(clean(page.querySelector('.nothing-missing-panel gr-empty-state'))).toContain(title + message);
  });

  describe('no open question, but a store path without a known package', () => {
    const incompletePage = (fields: Partial<ReleaseSbomResponse> = {}) => buildSbomPage({ packages: [{ ...rows[0], dependencies_unknown: true }], state: { type: 'ready', open_questions: 0, open_questions_can_change: false, all_packages_known: false }, ...fields });
    const badge = (page: ParentNode) => clean(page.querySelector('gr-status-badge[slot=after-title]'));

    it.each([false, true])('is incomplete on the page and can be published with a reason, lock file reader timed out: %s', async (open_questions_can_change) => {
      const state = { type: 'ready', open_questions: 0, open_questions_can_change, has_unread_lock_files: false, all_packages_known: false } as const;
      const { fixture, page } = await show({ questions: [], getReleaseSbom: () => of(incompletePage({ state })) });
      expect(badge(page)).toBe('Incomplete');
      await press(fixture, page, 'To fix');
      expect(clean(page.querySelector('.nothing-missing-panel gr-empty-state'))).toContain('Incomplete SBOMAt least one store path of this release has no known package.');
      await press(fixture, page, 'Publish');
      expect(clean(dialog())).toContain('Reason for the missing data');
    });

    it('unread lock files keep their own text', async () => {
      const state = { type: 'ready', open_questions: 0, open_questions_can_change: true, has_unread_lock_files: true, all_packages_known: false } as const;
      const { fixture, page } = await show({ questions: [], getReleaseSbom: () => of(incompletePage({ state, unread_lock_files: ['Cargo.lock'] })) });
      expect(badge(page)).toBe('0 to fix so far');
      await press(fixture, page, 'To fix');
      expect(clean(page.querySelector('.nothing-missing-panel gr-empty-state'))).toContain('Nothing to fix so far');
    });
  });

  it('the count of packages with unknown dependencies can change while packages are read', async () => {
    const packages = rows.map((row, index) => ({ ...row, dependencies_unknown: index > 1 }));
    const { page, fixture, api, frames } = await show({ getReleaseSbom: () => of(buildSbomPage({ packages, packages_being_read: true })) });
    expect(find(page, '2 packages with unknown dependencies so far')).toBeDefined();
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ packages })));
    frames.next(releaseEvent);
    await settle(fixture, 350);
    expect(find(page, '2 packages with unknown dependencies')).toBeDefined();
  });

  it('the menu links to the product settings', async () => {
    const { page, fixture } = await show();
    await press(fixture, page, 'Actions for gateway 2.4.0');
    expect(findByText(document, 'Product settings')!.getAttribute('href')).toBe('/project/acme/task/gateway/releases/p1/settings');
  });

  it('two unknown files of one package are two questions, answering one keeps the other', async () => {
    const { page, fixture, api } = await show({ questions: [firstFile, secondFile] });
    expect(clean(page.querySelector('app-open-question-list'))).toContain('a.lock');
    expect(clean(page.querySelector('app-open-question-list'))).toContain('b.lock');
    api.saveAnswers.mockReturnValueOnce(of(savedPage([secondFile])));
    page.querySelector<HTMLInputElement>('input[value=lists_no_packages]')!.click();
    await settle(fixture);
    const reason = page.querySelector<HTMLInputElement>('#no-packages-reason')!;
    reason.value = 'Test data';
    reason.dispatchEvent(new Event('input'));
    await press(fixture, page, 'Save and next');
    expect(api.saveAnswers.mock.calls[0][1].answers).toEqual([expect.objectContaining({ package: 'gateway@2.4.0', question: 'lock-file:a.lock' })]);
    expect(rowNames(page)).toHaveLength(1);
    expect(heading(page)).toBe('Contents of b.lock');
  });

  it('Save and next saves and shows the next question', async () => {
    const { page, fixture, api } = await show();
    await press(fixture, page, 'Save and next');
    expect(api.saveAnswers).toHaveBeenCalledWith('r1', expect.objectContaining({ evaluation: 'e1', answers: [expect.objectContaining({ package: 'ring@0.17.8', value: 'MIT' })] }));
    expect(heading(page)).toBe('License of hyper');
    expect(rowNames(page)).toEqual(['hyper', 'zlib']);
  });

  it('Skip keeps it in the list', async () => {
    const { page, fixture, api } = await show();
    await press(fixture, page, 'Skip');
    expect(api.saveAnswers).not.toHaveBeenCalled();
    expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
    expect(heading(page)).toBe('License of hyper');
  });

  it('last answer shows the complete state', async () => {
    const { page, fixture, api } = await show({ questions: [ring] });
    api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
    expect(find(page, 'Save and next')).toBeUndefined();
    await press(fixture, page, 'Save');
    expect(clean(page)).toContain('Nothing is missing');
    expect(clean(page.querySelector('h1'))).toBe('SBOM of gateway 2.4.0');
    expect(document.activeElement?.textContent).toContain('Nothing is missing');
  });

  it('Undo of the toast brings the question back', async () => {
    const { page, fixture, api, notify } = await show();
    await press(fixture, page, 'Save and next');
    expect(notify.successWithUndo.mock.calls[0][0]).toBe('Saved: MIT');
    notify.successWithUndo.mock.calls[0][1]();
    await settle(fixture);
    expect(api.undoAnswers).toHaveBeenCalledWith('r1', 'g1', { evaluation: 'e1', change_key: 'k2' });
    expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
    expect(heading(page)).toBe('License of ring');
  });

  it('Undo during a save waits for it', async () => {
    const { page, fixture, api, notify } = await show();
    await press(fixture, page, 'Save and next');
    const reply = new Subject<SaveAnswersResponse>();
    api.saveAnswers.mockReturnValueOnce(reply);
    await press(fixture, page, 'Save and next');
    const undone = new Subject<SaveAnswersResponse>();
    api.undoAnswers.mockReturnValueOnce(undone);
    notify.successWithUndo.mock.calls[0][1]();
    await settle(fixture);
    expect(api.undoAnswers).not.toHaveBeenCalled();
    const second = savedPage([zlib], [], 'g2', 'k3');
    reply.next({ ...second, sbom: { ...second.sbom, evaluation: 'e2' } });
    await settle(fixture);
    expect(api.undoAnswers).toHaveBeenCalledWith('r1', 'g1', { evaluation: 'e2', change_key: 'k3' });
    await press(fixture, page, 'Save');
    expect(api.saveAnswers).toHaveBeenCalledTimes(2);
    undone.next(savedPage([ring, zlib]));
    await settle(fixture);
    expect(rowNames(page)).toEqual(['ring', 'zlib']);
    expect(heading(page)).toBe('License of ring');
  });

  it('Undo of an answer for several questions returns to the first of them in the list', async () => {
    const { page, fixture, api, notify } = await show({ questions: [ring, zlib] });
    check(page, 'Select all of Missing license')!.click();
    await settle(fixture);
    await press(fixture, page, 'Answer selected, 2 questions');
    await choose(fixture, 'license');
    await typeLicense(fixture, 'MIT');
    api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
    await press(fixture, page, 'Save');
    expect(clean(page)).toContain('Nothing is missing');
    notify.successWithUndo.mock.calls[0][1]();
    await settle(fixture);
    expect(clean(document.activeElement)).toContain('ring');
    expect(document.activeElement?.closest('app-open-question-list')).not.toBeNull();
    expect(page.querySelector('gr-list-detail-layout')!.classList).not.toContain('shows-opened-entry');
    expect(heading(page)).toBe('License of ring');
  });

  it('accepts all suggestions after a dialog that lists them, unticked ones stay', async () => {
    const { page, fixture, api } = await show();
    await press(fixture, page, 'Accept 2 suggestions');
    expect(clean(dialog())).toContain('ring');
    expect(clean(dialog())).toContain('Apache-2.0');
    expect(clean(dialog())).not.toContain('zlib');
    check(dialog()!, 'hyper')!.click();
    await settle(fixture);
    api.saveAnswers.mockReturnValueOnce(of(savedPage([hyper, zlib])));
    await press(fixture, dialog()!, 'Accept 1');
    expect(api.saveAnswers).toHaveBeenCalledTimes(1);
    expect(api.saveAnswers.mock.calls[0][1].answers.map((answer) => answer.package)).toEqual(['ring@0.17.8']);
    expect(rowNames(page)).toEqual(['hyper', 'zlib']);
  });

  it('Accept leaves out different suggestions, the dialog says how many questions stay, the form shows all without a choice', async () => {
    const curl = buildOpenQuestion({ package: 'curl@8', suggestions: [mit, { value: 'curl', found_in: 'nixpkgs', invalid_spdx_expression: false }], suggestions_differ: true });
    const { page, fixture, api } = await show({ questions: [curl, ring, hyper, zlib] });
    const form = page.querySelector('app-package-question-step')!;
    expect(clean(form)).toMatch(/MIT ?Found in LICENSE.*curl ?From nixpkgs/);
    expect(form.querySelector('input[type=radio]:checked')).toBeNull();
    await press(fixture, page, 'Accept 2 suggestions');
    expect(clean(dialog())).toContain('Own answer needed: 2 of 4 questions');
    expect(clean(dialog())).not.toContain('curl');
    api.saveAnswers.mockReturnValueOnce(of(savedPage([curl, zlib])));
    await press(fixture, dialog()!, 'Accept 2');
    expect(api.saveAnswers.mock.calls[0][1].answers.map((answer) => answer.package)).toEqual(['ring@0.17.8', 'hyper@1.4.0']);
    expect(rowNames(page)).toEqual(['curl', 'zlib']);
  });

  it('the dialog says nothing about other questions if Accept covers the whole group', async () => {
    const { page, fixture } = await show({ questions: [ring, hyper] });
    await press(fixture, page, 'Accept 2 suggestions');
    expect(clean(dialog())).not.toContain('Own answer');
  });

  it('a failed save of all suggestions keeps the dialog with its ticks', async () => {
    const { page, fixture, api } = await show();
    await press(fixture, page, 'Accept 2 suggestions');
    api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('Database is down', 500)));
    await press(fixture, dialog()!, 'Accept 2');
    expect(clean(dialog())).toContain('Database is down');
  });

  it('Answer selected saves one request', async () => {
    const { page, fixture, api } = await show();
    check(page, 'Select ring 0.17.8')!.click();
    check(page, 'Select zlib 1.3')!.click();
    await settle(fixture);
    await press(fixture, page, 'Answer selected, 2 questions');
    expect(heading(page)).toBe('License of 2 packages');
    await choose(fixture, 'license');
    await typeLicense(fixture, 'MIT');
    api.saveAnswers.mockReturnValueOnce(of(savedPage([hyper])));
    await press(fixture, page, 'Save and next');
    expect(api.saveAnswers).toHaveBeenCalledTimes(1);
    expect(api.saveAnswers.mock.calls[0][1].answers.map((answer) => [answer.package, answer.value])).toEqual([['ring@0.17.8', 'MIT'], ['zlib@1.3', 'MIT']]);
    expect(heading(page)).toBe('License of hyper');
  });

  describe('libraries of several programs', () => {
    const programQuestion = (id: string, libraries: string[], suggested = libraries) => buildOpenQuestion({
      package: id, kind: { type: 'static_libraries_linked', libraries, unreadable_libraries: [] }, field: 'contents', question: 'static-libraries',
      suggestions: suggested.length ? [{ value: JSON.stringify({ libraries: suggested }), found_in: 'the build environment of the static program', invalid_spdx_expression: false }] : [],
    });
    const mount = programQuestion('wrapper-mount@1', ['libcap', 'musl']);
    const sudo = programQuestion('wrapper-sudo@1', ['libcap', 'musl']);
    const ping = programQuestion('wrapper-ping@1', ['libcap', 'libidn2']);
    const boxes = (page: ParentNode) => [...page.querySelectorAll('app-package-question-step gr-checkbox')].map((box) => [clean(box), box.querySelector('input')!.checked]);
    const openAll = async (questions: OpenQuestion[]) => {
      const context = await show({ questions });
      check(context.page, 'Select all of Libraries inside programs')!.click();
      await settle(context.fixture);
      await press(context.fixture, context.page, `Answer selected, ${questions.length} questions`);
      return context;
    };

    it('the same list shows its checkboxes once and saves one request', async () => {
      const { page, fixture, api, notify } = await openAll([mount, sudo]);
      expect(heading(page)).toBe('Libraries inside 2 packages');
      expect(boxes(page)).toEqual([['libcap', true], ['musl', true]]);
      expect(page.querySelector('app-package-question-step gr-label-explanation-button')).toBeNull();
      check(page, 'musl')!.click();
      api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
      await press(fixture, page, 'Save');
      expect(api.saveAnswers).toHaveBeenCalledTimes(1);
      expect(api.saveAnswers.mock.calls[0][1].answers.map(({ package: id, value }) => [id, value])).toEqual([['wrapper-mount@1', { libraries: ['libcap'] }], ['wrapper-sudo@1', { libraries: ['libcap'] }]]);
      expect(notify.successWithUndo.mock.calls[0][0]).toBe('Saved: libcap');
    });

    it('different lists show each library once, a program gets only libraries of its own list', async () => {
      const { page, fixture, api, notify } = await openAll([mount, ping]);
      expect(boxes(page)).toEqual([['libcap', true], ['libidn2', true], ['musl', true]]);
      expect(page.querySelector('app-package-question-step gr-label-explanation-button')).not.toBeNull();
      check(page, 'libcap')!.click();
      api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
      await press(fixture, page, 'Save');
      expect(api.saveAnswers.mock.calls[0][1].answers.map(({ package: id, value }) => [id, value])).toEqual([['wrapper-mount@1', { libraries: ['musl'] }], ['wrapper-ping@1', { libraries: ['libidn2'] }]]);
      expect(notify.successWithUndo.mock.calls[0][0]).toBe('Saved: libidn2 and musl');
    });

    it('a program without a suggestion starts without ticks and is not accepted', async () => {
      const unknown = programQuestion('wrapper-sudo@1', ['libcap'], []);
      const { page, fixture } = await show({ questions: [mount, unknown] });
      await press(fixture, page, 'Accept 1 suggestion');
      expect([...dialog()!.querySelectorAll('li')].map(clean)).toEqual(['wrapper-mount 1 libcap, musl Found in the build environment of the static program']);
      TestBed.resetTestingModule();
      const other = { ...unknown, package: 'wrapper-ping@1' };
      expect(boxes((await openAll([unknown, other])).page)).toEqual([['libcap', false]]);
    });

    it('a refresh keeps the ticks and adds a new library without a tick', async () => {
      const { page, fixture, api, frames } = await openAll([mount, ping]);
      check(page, 'libcap')!.click();
      await settle(fixture);
      const questions = [programQuestion('wrapper-mount@1', ['libcap', 'libseccomp', 'musl']), ping];
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions, packages: rows, change_key: 'k3' })));
      frames.next(releaseEvent);
      await settle(fixture, 400);
      expect(boxes(page)).toEqual([['libcap', false], ['libidn2', true], ['libseccomp', false], ['musl', true]]);
    });

    it('a refused save shows the lists of the server and keeps the ticks', async () => {
      const { page, fixture, api } = await openAll([mount, ping]);
      check(page, 'libcap')!.click();
      await settle(fixture);
      api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('The question changed', 409)));
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [mount, programQuestion('wrapper-ping@1', ['libcap'])], packages: rows, change_key: 'k3' })));
      await press(fixture, page, 'Save');
      expect(boxes(page)).toEqual([['libcap', false], ['musl', true]]);
      expect(clean(page.querySelector('app-package-question-step [role=alert]'))).not.toBe('');
      expect(rowNames(page)).toEqual(['wrapper-mount', 'wrapper-ping']);
    });

    it('Accept saves all listed libraries of each program', async () => {
      const { page, fixture, api, notify } = await show({ questions: [mount, ping] });
      await press(fixture, page, 'Accept 2 suggestions');
      expect(clean(dialog())).toContain('Accept suggested library lists');
      expect(clean(dialog())).toContain('libcap, libidn2');
      api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
      await press(fixture, dialog()!, 'Accept 2');
      expect(api.saveAnswers).toHaveBeenCalledTimes(1);
      expect(api.saveAnswers.mock.calls[0][1].answers.map(({ value }) => value)).toEqual([{ libraries: ['libcap', 'musl'] }, { libraries: ['libcap', 'libidn2'] }]);
      expect(notify.successWithUndo.mock.calls[0][0]).toBe('Saved: 2 library lists');
    });

    it('Accept leaves out programs with another earlier answer, their form shows it', async () => {
      const earlier = (question: OpenQuestion, libraries: string[]) =>
        ({ ...question, suggestions: [{ value: JSON.stringify({ libraries }), found_in: 'earlier answer', invalid_spdx_expression: false }] });
      const [outdated, none] = [earlier(sudo, ['musl-old']), earlier(ping, [])];
      const { page, fixture, api } = await show({ questions: [mount, outdated, none] });
      await press(fixture, page, 'Accept 1 suggestion');
      expect([...dialog()!.querySelectorAll('li')].map(clean)).toEqual(['wrapper-mount 1 libcap, musl Found in the build environment of the static program']);
      api.saveAnswers.mockReturnValueOnce(of(savedPage([outdated, none])));
      await press(fixture, dialog()!, 'Accept 1');
      expect(api.saveAnswers.mock.calls[0][1].answers.map(({ package: id }) => id)).toEqual(['wrapper-mount@1']);
      expect(rowNames(page)).toEqual(['wrapper-sudo', 'wrapper-ping']);
      expect(page.querySelector('app-open-question-list [aria-label^=Accept]')).toBeNull();
      await openRow(fixture, 0);
      expect(clean(page.querySelector('app-package-question-step'))).toContain('Your earlier answer: musl-old');
      expect(boxes(page)).toEqual([['libcap', false], ['musl', false]]);
      await openRow(fixture, 1);
      expect(clean(page.querySelector('app-package-question-step'))).toContain('None of these');
    });
  });

  it('Accept ignores several extra lock files with one request', async () => {
    const file = (path: string) => buildOpenQuestion({
      package: 'zlib@1.3', kind: { type: 'subfolder_lock_file_lists_program' }, field: 'contents', question: `use-lock-file:${path}`, file: path,
      suggestions: [{ value: 'no_other_packages', found_in: 'earlier answer', invalid_spdx_expression: false }],
    });
    const { page, fixture, api, notify } = await show({ questions: [file('src/docs/yarn.lock'), file('src/tests/yarn.lock')] });
    await press(fixture, page, 'Accept 2 suggestions');
    expect([...dialog()!.querySelectorAll('li')].map(clean)).toEqual([
      'zlib 1.3 · docs/yarn.lock Ignore the lock file Your earlier answer',
      'zlib 1.3 · tests/yarn.lock Ignore the lock file Your earlier answer',
    ]);
    api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
    await press(fixture, dialog()!, 'Accept 2');
    expect(api.saveAnswers).toHaveBeenCalledTimes(1);
    expect(api.saveAnswers.mock.calls[0][1].answers.map(({ question, value }) => [question, value])).toEqual([
      ['use-lock-file:src/docs/yarn.lock', 'no_other_packages'], ['use-lock-file:src/tests/yarn.lock', 'no_other_packages'],
    ]);
    expect(notify.successWithUndo.mock.calls[0][0]).toBe('Saved: 2 answers');
  });

  it('tells the same file of two source folders apart in the list, the form and the dialog', async () => {
    const file = (path: string, id = 'zlib@1.3') => buildOpenQuestion({
      package: id, kind: { type: 'subfolder_lock_file_lists_program' }, field: 'contents', question: `use-lock-file:${path}`, file: path,
      suggestions: [{ value: 'no_other_packages', found_in: 'earlier answer', invalid_spdx_expression: false }],
    });
    const { page, fixture } = await show({ questions: [file('srcs.0!/app/Cargo.lock'), file('srcs.1!/app/Cargo.lock'), file('srcs.2!/app/Cargo.lock', 'ring@0.17.8')] });
    const rowPaths = () => [...page.querySelectorAll('app-open-question-list li')].map((row) => /(srcs\.\d\/)?app\/Cargo\.lock/.exec(clean(row))?.[0]);
    expect(rowPaths().sort()).toEqual(['app/Cargo.lock', 'srcs.0/app/Cargo.lock', 'srcs.1/app/Cargo.lock']);
    await openRow(fixture, rowPaths().indexOf('srcs.1/app/Cargo.lock'));
    expect(heading(page)).toBe('Packages of zlib in srcs.1/app/Cargo.lock');
    expect(clean(page.querySelector('app-package-question-step header'))).toContain('File: srcs.1/app/Cargo.lock');
    await press(fixture, page, 'Accept 3 suggestions');
    expect(clean(dialog())).toContain('zlib 1.3 · srcs.0/app/Cargo.lock');
    expect(clean(dialog())).toContain('zlib 1.3 · srcs.1/app/Cargo.lock');
  });

  it('the dialog says that an answer counts for more packages', async () => {
    const shared = buildOpenQuestion({
      package: 'zlib@1.3', kind: { type: 'unknown_lock_file' }, field: 'contents', question: 'lock-file:src/web/yarn.lock', file: 'src/web/yarn.lock', other_package_ids: ['ring@0.17.8'],
      suggestions: [{ value: JSON.stringify({ packages: [{ name: 'react', version: '19' }] }), found_in: 'earlier answer', invalid_spdx_expression: false }],
    });
    const { page, fixture } = await show({ questions: [shared, { ...shared, package: 'hyper@1.4.0', question: 'other', other_package_ids: [] }] });
    await press(fixture, page, 'Accept 2 suggestions');
    const details = [...dialog()!.querySelectorAll('li .package')].map(clean);
    expect(details).toContain('zlib 1.3 · web/yarn.lock · in 2 packages');
    expect(details).toContain('hyper 1.4.0 · web/yarn.lock');
  });

  it('the dialog shows all values it saves for the packages of an earlier answer', async () => {
    const binary = (id: string, packages: object[]) => buildOpenQuestion({
      package: id, kind: { type: 'program_without_package_list' }, field: 'contents', question: 'bin/tool', file: 'bin/tool',
      suggestions: [{ value: JSON.stringify({ packages }), found_in: 'earlier answer', invalid_spdx_expression: false }],
    });
    const typed = [
      { name: 'zlib', version: '1.3', license: 'GPL-3.0-only', author: 'Old Vendor', purl: 'pkg:generic/zlib@1.2', cpe: null },
      { name: 'openssl', version: '3.5' },
      { name: 'musl', version: '', cpe: 'cpe:2.3:a:musl:musl:1.2', source: 'https://musl.libc.org' },
    ];
    const { page, fixture, api } = await show({ questions: [binary('ring@0.17.8', typed), binary('hyper@1.4.0', typed.slice(1, 2))] });
    await press(fixture, page, 'Accept 2 suggestions');
    const [detailed, plain] = [...dialog()!.querySelectorAll('li .value')];
    expect([...detailed.children].map(clean)).toEqual([
      'zlib 1.3 License: GPL-3.0-only · Creator: Old Vendor · Package URL: pkg:generic/zlib@1.2',
      'openssl 3.5',
      'musl CPE: cpe:2.3:a:musl:musl:1.2 · Source URL: https://musl.libc.org',
      'Your earlier answer',
    ]);
    expect(clean(plain)).toBe('openssl 3.5 Your earlier answer');
    await press(fixture, dialog()!, 'Accept 2');
    expect(api.saveAnswers.mock.calls[0][1].answers[0].value).toEqual({ packages: typed });
  });

  it('the form names the version of packages with the same name', async () => {
    const older = buildOpenQuestion({ package: 'disk-tool@1.0', same_license_file: ['disk-tool@2.0', 'zlib@1.3'] });
    const newer = buildOpenQuestion({ package: 'disk-tool@2.0' });
    const packages = [...rows, buildPackageRow('disk-tool@1.0'), buildPackageRow('disk-tool@2.0')];
    const questions = [older, newer, zlib];
    const { page, fixture } = await show({ questions, getReleaseSbom: () => of(buildSbomPage({ questions, packages })) });
    await openRow(fixture, 0);
    await choose(fixture, 'license');
    expect(heading(page)).toBe('License of disk-tool 1.0');
    expect(clean(page.querySelector('app-package-question-step'))).toContain('Also for disk-tool 2.0, which');
    expect(clean(page.querySelector('app-package-question-step'))).toContain('Also for zlib, which');
    check(page, 'Select all of Missing license')!.click();
    await settle(fixture);
    await press(fixture, page, 'Answer selected, 3 questions');
    expect(clean(page.querySelector('app-package-question-step header .fact'))).toBe('disk-tool 1.0, disk-tool 2.0 and zlib');
  });

  it('what was typed for several packages belongs to this selection', async () => {
    const { page, fixture } = await show();
    const openFor = async (...labels: string[]) => {
      for (const label of labels) check(page, `Select ${label}`)!.click();
      await settle(fixture);
      await press(fixture, page, 'Answer selected, 2 questions');
    };
    await openFor('ring 0.17.8', 'zlib 1.3');
    await choose(fixture, 'license');
    await typeLicense(fixture, 'ISC');
    await openFor('zlib 1.3', 'hyper 1.4.0');
    expect(typedLicense(page)).toBeUndefined();
    await openFor('hyper 1.4.0', 'zlib 1.3');
    expect(typedLicense(page)).toBe('ISC');
  });

  describe('Accept next to the open form for several questions', () => {
    const openForm = async (...labels: string[]) => {
      const context = await show();
      for (const label of labels) check(context.page, `Select ${label}`)!.click();
      await settle(context.fixture);
      await press(context.fixture, context.page, `Answer selected, ${labels.length} questions`);
      return context;
    };
    const accept = async ({ page, fixture, api }: Awaited<ReturnType<typeof openForm>>, open: OpenQuestion[], unticked?: string) => {
      [...page.querySelectorAll<HTMLInputElement>('app-open-question-list li input:checked')].slice(1).forEach((box) => box.click());
      await settle(fixture);
      await press(fixture, page, 'Accept 2 suggestions');
      if (unticked) check(dialog()!, unticked)!.click();
      await settle(fixture);
      api.saveAnswers.mockReturnValueOnce(of(savedPage(open)));
      await press(fixture, dialog()!, unticked ? 'Accept 1' : 'Accept 2');
    };
    const typeIsc = async (fixture: ComponentFixture<unknown>) => {
      await choose(fixture, 'license');
      await typeLicense(fixture, 'ISC');
    };

    it('closes the form of questions that all got their answer', async () => {
      const context = await openForm('ring 0.17.8', 'hyper 1.4.0');
      await typeIsc(context.fixture);
      await accept(context, [zlib]);
      expect(heading(context.page)).toBe('License of zlib');
      expect(typedLicense(context.page)).toBeUndefined();
      expect(context.page.querySelectorAll('app-open-question-list li input:checked')).toHaveLength(0);
      expect(context.api.saveAnswers).toHaveBeenCalledTimes(1);
    });

    it('keeps the form and the typed text for the only question that stays open', async () => {
      const context = await openForm('ring 0.17.8', 'hyper 1.4.0', 'zlib 1.3');
      await typeIsc(context.fixture);
      await accept(context, [zlib]);
      expect(heading(context.page)).toBe('License of zlib');
      expect(typedLicense(context.page)).toBe('ISC');
      context.api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
      await press(context.fixture, context.page, 'Save');
      expect(context.api.saveAnswers.mock.calls[1][1].answers).toMatchObject([{ package: 'zlib@1.3', value: 'ISC' }]);
    });

    it('keeps the form and the typed text for several questions that stay open', async () => {
      const context = await openForm('ring 0.17.8', 'hyper 1.4.0', 'zlib 1.3');
      await typeIsc(context.fixture);
      await accept(context, [hyper, zlib], 'hyper');
      expect(heading(context.page)).toBe('License of 2 packages');
      expect(typedLicense(context.page)).toBe('ISC');
      context.api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
      await press(context.fixture, context.page, 'Save');
      expect(context.api.saveAnswers.mock.calls[1][1].answers.map(({ package: id }) => id)).toEqual(['hyper@1.4.0', 'zlib@1.3']);
    });

    it('keeps the text of the open form, not older text for the question that stays open', async () => {
      const context = await show();
      await openRow(context.fixture, 2);
      await choose(context.fixture, 'license');
      await typeLicense(context.fixture, 'Zlib');
      for (const label of ['ring 0.17.8', 'zlib 1.3']) check(context.page, `Select ${label}`)!.click();
      await settle(context.fixture);
      await press(context.fixture, context.page, 'Answer selected, 2 questions');
      await typeIsc(context.fixture);
      await accept(context, [zlib]);
      expect(heading(context.page)).toBe('License of zlib');
      expect(typedLicense(context.page)).toBe('ISC');
    });

    it('keeps the text of the open form, not that of another selection', async () => {
      const context = await openForm('ring 0.17.8', 'zlib 1.3');
      await choose(context.fixture, 'license');
      await typeLicense(context.fixture, 'Zlib');
      for (const label of ['ring 0.17.8', 'hyper 1.4.0']) check(context.page, `Select ${label}`)!.click();
      await settle(context.fixture);
      await press(context.fixture, context.page, 'Answer selected, 2 questions');
      await typeIsc(context.fixture);
      await accept(context, [zlib]);
      expect(heading(context.page)).toBe('License of zlib');
      expect(typedLicense(context.page)).toBe('ISC');
    });

    it('Undo brings back the text typed for the answered questions', async () => {
      const context = await openForm('ring 0.17.8', 'hyper 1.4.0');
      const { page, fixture, notify } = context;
      await typeIsc(fixture);
      await openRow(fixture, 0);
      await choose(fixture, 'license');
      await typeLicense(fixture, 'Zlib');
      await accept(context, [zlib]);
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      await openRow(fixture, 0);
      expect(heading(page)).toBe('License of ring');
      expect(typedLicense(page)).toBe('Zlib');
      for (const label of ['ring 0.17.8', 'hyper 1.4.0']) check(page, `Select ${label}`)!.click();
      await settle(fixture);
      await press(fixture, page, 'Answer selected, 2 questions');
      expect(typedLicense(page)).toBe('ISC');
    });

    it('Undo leaves out text for questions that stay closed', async () => {
      const context = await openForm('ring 0.17.8', 'hyper 1.4.0');
      const { page, fixture, api, notify } = context;
      await openRow(fixture, 0);
      await typeIsc(fixture);
      await openRow(fixture, 1);
      await typeIsc(fixture);
      await accept(context, [zlib]);
      api.undoAnswers.mockReturnValueOnce(of(savedPage([ring, zlib], [], 'g9', 'k9')));
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      await openRow(fixture, 0);
      expect(typedLicense(page)).toBe('ISC');
      expect(rowNames(page)).toEqual(['ring', 'zlib']);
      expect(fixture.componentInstance['drafts']().size).toBe(1);
    });

    it('keeps text typed for another question', async () => {
      const context = await openForm('ring 0.17.8', 'hyper 1.4.0');
      await openRow(context.fixture, 2);
      await typeIsc(context.fixture);
      await accept(context, [zlib]);
      expect(heading(context.page)).toBe('License of zlib');
      expect(typedLicense(context.page)).toBe('ISC');
    });
  });

  it('a save keeps the ticks of the other questions', async () => {
    const { page, fixture } = await show();
    for (const label of ['ring 0.17.8', 'hyper 1.4.0', 'zlib 1.3']) check(page, `Select ${label}`)!.click();
    await settle(fixture);
    await press(fixture, page, 'Save and next');
    expect(find(page, 'Answer selected, 2 questions')).toBeDefined();
  });

  it('Answer selected is always the last button of a group and enabled from two ticks on', async () => {
    const { page, fixture } = await show();
    const buttons = () => [...page.querySelectorAll<HTMLButtonElement>('app-open-question-list section:first-of-type .actions button[grButton]')];
    const labels = () => buttons().map((button) => clean(button.querySelector('.gr-button__label')));
    const before = labels();
    expect(before.at(-1)).toBe('Answer selected');
    for (const [label, disabled] of [['ring 0.17.8', true], ['hyper 1.4.0', false]] as const) {
      check(page, `Select ${label}`)!.click();
      await settle(fixture);
      expect(buttons().at(-1)!.disabled).toBe(disabled);
      expect(labels()).toEqual(before);
    }
  });

  it('two lock files get the same reason, also when it is their only common answer', async () => {
    const tooLarge = { ...secondFile, kind: { type: 'lock_file_too_large' } as const };
    for (const other of [secondFile, tooLarge]) {
      const { page, fixture, api } = await show({ questions: [firstFile, other] });
      check(page, 'Select all of Unknown contents')!.click();
      await settle(fixture);
      await press(fixture, page, 'Answer selected, 2 questions');
      api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
      expect(heading(page)).toBe('Contents of 2 files');
      expect(clean(page.querySelector('app-package-question-step header .fact'))).toBe('gateway');
      expect(clean(page.querySelector('app-package-question-step .choices'))).toContain('It lists no packages');
      if (other === secondFile) await choose(fixture, 'lists_no_packages');
      await type(fixture, '#no-packages-reason', 'Only settings');
      await press(fixture, page, 'Save');
      expect(api.saveAnswers.mock.calls[0]?.[1].answers).toEqual(
        [firstFile, other].map(({ question }) => ({ package: 'gateway@2.4.0', field: 'contents', question, value: 'lists_no_packages', reason: 'Only settings' })),
      );
      TestBed.resetTestingModule();
    }
  });

  it('offers no same answer to questions without a common one', async () => {
    const subfolder = { ...secondFile, kind: { type: 'subfolder_lock_file_lists_program' } as const };
    const tooLarge = { ...firstFile, kind: { type: 'lock_file_too_large' } as const };
    const { page, fixture, notify } = await show({ questions: [tooLarge, subfolder] });
    const before = heading(page);
    check(page, 'Select all of Unknown contents')!.click();
    await settle(fixture);
    await press(fixture, page, 'Answer selected, 2 questions');
    expect(notify.notice).toHaveBeenCalledExactlyOnceWith('1 lock file and 1 lock file in a subfolder have no common answer.');
    expect(heading(page)).toBe(before);
  });

  it('Look up public packages stands in the headers of Missing license and Missing creator, fills suggestions, is hidden when the server has it switched off, names packages without result', async () => {
    const libfoo = buildOpenQuestion({ package: 'libfoo@1' });
    const stdlib = buildOpenQuestion({ package: 'stdlib@go1.24' });
    const packages = [...rows, buildPackageRow('libfoo@1'), buildPackageRow('stdlib@go1.24', { license_lookup_available: false })];
    const creatorOf = (question: OpenQuestion): OpenQuestion => ({ ...question, kind: { type: 'missing_creator' }, field: 'creator' });
    const questions = [zlib, libfoo, stdlib, creatorOf(zlib), creatorOf(libfoo)];
    const { page, fixture, api } = await show({ questions, getReleaseSbom: () => of(buildSbomPage({ questions, packages })) });
    const group = (name: string) => page.querySelector<HTMLElement>(`section[aria-label="${name}"]`)!;
    expect(find(group('Missing license'), 'Look up public packages')).toBeDefined();
    await press(fixture, group('Missing creator'), 'Look up public packages');
    expect(api.lookUpLicenses).toHaveBeenCalledWith('r1', ['zlib@1.3', 'libfoo@1']);
    expect(find(group('Missing license'), 'Accept 1 suggestion')).toBeDefined();
    expect(clean(page.querySelector('app-package-question-step'))).toContain('deps.acme.example');
    expect(clean(group('Missing license'))).toMatch(/No license found for libfoo(?! and)/);
    expect(clean(group('Missing creator'))).toContain('Suggestion: madler <https://github.com/madler>');
    expect(clean(group('Missing creator'))).toMatch(/No creator found for libfoo(?! and)/);
    expect(find(group('Missing creator'), 'Accept 1 suggestion')).toBeDefined();
    expect(find(page, 'Look up public packages')).toBeUndefined();
    expect(page.querySelector<HTMLInputElement>('app-package-question-step input[type=radio]')!.checked).toBe(true);
    const licenseReason = () => clean(page.querySelector('app-package-question-step'));
    expect(licenseReason()).not.toContain('source repository');
    group('Missing creator').querySelector<HTMLButtonElement>('li button')!.click();
    await settle(fixture);
    expect(licenseReason()).toContain('Found in deps.acme.example, source repository github.com/madler/zlib');
    TestBed.resetTestingModule();
    const off = await show({ questions: [zlib], getReleaseSbom: () => of(buildSbomPage({ questions: [zlib], packages: rows, license_lookup_host: null })) });
    expect(find(off.page, 'Look up public packages')).toBeUndefined();
  });

  it('a looked-up license next to a license name of nixpkgs is no suggestion for Accept', async () => {
    const unfree = { ...zlib, suggestions: [{ value: 'unfree', found_in: 'nixpkgs', invalid_spdx_expression: true }] };
    const { page, fixture } = await show({ questions: [unfree] });
    await press(fixture, page, 'Look up public packages');
    expect(clean(page.querySelector('app-package-question-step'))).toContain('deps.acme.example');
    expect(page.querySelector('app-package-question-step input[type=radio]:checked')).toBeNull();
    expect(page.querySelector('app-open-question-list [aria-label^=Accept]')).toBeNull();
  });

  it('a package with another looked-up license has no tick until the user sets it', async () => {
    const libfoo = buildOpenQuestion({ package: 'libfoo@1', same_license_file: ['libbar@2', 'zlib@1.3'] });
    const libbar = buildOpenQuestion({ package: 'libbar@1', other_package_ids: ['libbar@2'] });
    const questions = [libfoo, libbar, zlib];
    const packages = ['libfoo@1', 'libbar@1', 'libbar@2', 'zlib@1.3'].map((id) => buildPackageRow(id));
    const { page, fixture, api, frames } = await show({ questions, getReleaseSbom: () => of(buildSbomPage({ questions, packages })) });
    const found = (id: string, license: string) => ({ package: id, license, retryable: false });
    api.lookUpLicenses.mockReturnValueOnce(of([found('libfoo@1', 'MIT'), found('libbar@1', 'Apache-2.0'), found('zlib@1.3', 'MIT')]));
    await press(fixture, page, 'Look up public packages');
    await openRow(fixture, 0);
    const boxes = () => [...page.querySelectorAll<HTMLInputElement>('app-package-question-step gr-checkbox input')];
    const ticks = () => boxes().slice(0, 2).map(({ checked }) => checked);
    expect(heading(page)).toBe('License of libfoo');
    expect(ticks()).toEqual([false, true]);
    await choose(fixture, 'license');
    await typeLicense(fixture, 'Apache-2.0');
    expect(ticks()).toEqual([true, false]);

    await typeLicense(fixture, 'MIT');
    expect(ticks()).toEqual([false, true]);
    const newer = [{ ...libfoo, same_license_file: ['libbar@3', 'zlib@1.3'] }, { ...libbar, package: 'libbar@3', other_package_ids: [] }, zlib];
    const newerPackages = ['libfoo@1', 'libbar@3', 'zlib@1.3'].map((id) => buildPackageRow(id));
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e2', questions: newer, packages: newerPackages })));
    frames.next(releaseEvent);
    await settle(fixture, 350);
    expect(ticks()).toEqual([false, true]);
    boxes()[0].click();
    await settle(fixture);
    await press(fixture, page, 'Save and next');
    expect(api.saveAnswers.mock.calls[0][1].answers.map(({ package: id, value }) => [id, value])).toEqual([['libfoo@1', 'MIT'], ['libbar@3', 'MIT'], ['zlib@1.3', 'MIT']]);
  });

  it('an outage of the license database shows an error, keeps the button and tries only unanswered packages again', async () => {
    const libfoo = buildOpenQuestion({ package: 'libfoo@1' });
    const questions = [zlib, libfoo];
    const { page, fixture, api } = await show({ questions, getReleaseSbom: () => of(buildSbomPage({ questions, packages: [...rows, buildPackageRow('libfoo@1')] })) });
    const answers = (retryable: boolean) => of([
      { package: 'zlib@1.3', license: 'Zlib', retryable: false },
      { package: 'libfoo@1', license: retryable ? null : 'ISC', retryable },
    ]);
    api.lookUpLicenses.mockReturnValueOnce(answers(true));
    await press(fixture, page, 'Look up public packages');
    const list = page.querySelector('app-open-question-list')!;
    expect(clean(list.querySelector('[role=alert]'))).toBe('No answer from deps.acme.example for 1 package. Try again.');
    expect(clean(list)).not.toContain('No license found');
    expect(find(page, 'Accept 1 suggestion')).toBeDefined();
    api.lookUpLicenses.mockReturnValueOnce(answers(false));
    await press(fixture, page, 'Look up public packages');
    expect(api.lookUpLicenses).toHaveBeenLastCalledWith('r1', ['libfoo@1']);
    expect(list.querySelector('[role=alert]')).toBeNull();
    expect(find(page, 'Look up public packages')).toBeUndefined();
  });

  describe('results of Look up public packages after a reload of the page', () => {
    const libfoo = buildOpenQuestion({ package: 'libfoo@1' });
    const packages = [...rows, buildPackageRow('libfoo@1')];
    const found = [{ package: 'zlib@1.3', license: 'Zlib', retryable: false }, { package: 'libfoo@1', license: 'ISC', retryable: false }];
    const buildPage = (fields: Partial<ReleaseSbomResponse> = {}) => buildSbomPage({ questions: [zlib, libfoo], packages, ...fields });
    const open = (fields: Partial<ReleaseSbomResponse> = {}) => show({ getReleaseSbom: () => of(buildPage(fields)) });
    const suggestions = (page: HTMLElement) => clean(page.querySelector('app-open-question-list')).match(/Suggestion: (Zlib|ISC)/g) ?? [];

    async function lookUp() {
      const context = await open();
      context.api.lookUpLicenses.mockReturnValueOnce(of(found));
      await press(context.fixture, context.page, 'Look up public packages');
      expect(suggestions(context.page)).toEqual(['Suggestion: Zlib', 'Suggestion: ISC']);
      return context;
    }

    function reload(fields: Partial<ReleaseSbomResponse> = {}) {
      TestBed.resetTestingModule();
      return open(fields);
    }

    it('stay for the same state of the release', async () => {
      await lookUp();
      const { page, api } = await reload();
      expect(suggestions(page)).toEqual(['Suggestion: Zlib', 'Suggestion: ISC']);
      expect(find(page, 'Look up public packages')).toBeUndefined();
      expect(api.lookUpLicenses).not.toHaveBeenCalled();
    });

    it.each([
      ['another change key', { change_key: 'k7' }],
      ['another license database', { license_lookup_host: 'other.example' }],
      ['a look-up which is switched off', { license_lookup_host: null }],
    ])('are gone for %s', async (_name, fields) => {
      await lookUp();
      expect(sessionStorage.length).toBe(1);
      expect(suggestions((await reload(fields)).page)).toEqual([]);
      expect(sessionStorage.length).toBe(0);
    });

    it('stay for the other packages after an answer', async () => {
      const { api, fixture, page } = await lookUp();
      api.saveAnswers.mockReturnValueOnce(of(savedPage([libfoo], packages)));
      await press(fixture, page, 'Save and next');
      expect(JSON.stringify({ ...sessionStorage })).not.toContain('zlib');
      expect(suggestions((await reload({ change_key: 'k2' })).page)).toEqual(['Suggestion: ISC']);
    });

    it('are gone after a newer build', async () => {
      const { api, fixture, frames } = await lookUp();
      expect(sessionStorage.length).toBe(1);
      api.getReleaseSbom.mockReturnValue(of(buildPage({ evaluation: 'e2', change_key: 'k2' })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      expect(suggestions((await reload({ evaluation: 'e2', change_key: 'k2' })).page)).toEqual([]);
    });

    it('are missing without session storage, the look-up works', async () => {
      const blocked = () => {
        throw new DOMException('blocked', 'SecurityError');
      };
      const methods = (['setItem', 'getItem', 'removeItem'] as const).map((method) => vi.spyOn(Storage.prototype, method).mockImplementation(blocked));
      await lookUp();
      expect(suggestions((await reload()).page)).toEqual([]);
      for (const method of methods) method.mockRestore();
    });
  });

  it('the help next to the look-up says what Gradient sends for each kind of package', async () => {
    const { page, fixture } = await show({ questions: [zlib] });
    await press(fixture, page, 'Public package database');
    expect(clean(document.body)).toContain('sends only the checksum');
  });

  it('a second user answered meanwhile: shows the saved value and moves on', async () => {
    const { page, fixture, api } = await show();
    api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('The release was changed', 409)));
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [hyper, zlib], packages: [...rows.filter(({ id }) => id !== 'ring@0.17.8'), buildPackageRow('ring@0.17.8', { license: 'ISC' })] })));
    await press(fixture, page, 'Save and next');
    expect(clean(page)).toContain('ring: Another person answered this question. The answer is ISC.');
    expect(heading(page)).toBe('License of hyper');
  });

  it('a conflict on a question that is still open keeps the answer and its text', async () => {
    const { page, fixture, api } = await show();
    await choose(fixture, 'license');
    await typeLicense(fixture, 'BSD-3-Clause');
    api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('The release was changed', 409, 'release_changed_meanwhile')));
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e2', change_key: 'k5', questions: [ring, hyper], packages: rows })));
    await press(fixture, page, 'Save and next');
    expect(heading(page)).toBe('License of ring');
    expect(clean(page)).toContain('Check your answer and save again.');
    expect(typedLicense(page)).toBe('BSD-3-Clause');
    await press(fixture, page, 'Save and next');
    expect(api.saveAnswers.mock.calls[1][1]).toMatchObject({ evaluation: 'e2', change_key: 'k5' });
    expect(api.saveAnswers.mock.calls[1][1].answers[0].value).toBe('BSD-3-Clause');
  });

  it.each<[string, OpenQuestion[]]>([
    ['is still open', [ring, hyper, zlib]],
    ['was closed by another person', [hyper, zlib]],
  ])('a failed load after a refused save shows its reason and keeps the answer, the question %s', async (_name, questions) => {
    const { page, fixture, api, frames } = await show();
    await choose(fixture, 'license');
    await typeLicense(fixture, 'BSD-3-Clause');
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions, packages: rows })));
    frames.next(releaseEvent);
    await settle(fixture, 350);
    api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('Changed', 409, 'release_changed_meanwhile')));
    api.getReleaseSbom.mockReturnValueOnce(throwError(() => new ApiError('The server is offline', 0)));
    await press(fixture, page, 'Save and next');
    expect(clean(page)).toContain('The server is offline');
    expect(clean(page)).not.toContain('Check your answer and save again.');
    expect(heading(page)).toBe('License of ring');
    expect(typedLicense(page)).toBe('BSD-3-Clause');
  });

  it('a failed load does not hide why the server refused the answer', async () => {
    const { page, fixture, api } = await show();
    api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('This license is unknown', 400)));
    api.getReleaseSbom.mockReturnValueOnce(throwError(() => new ApiError('The server is offline', 0)));
    await press(fixture, page, 'Save and next');
    expect(clean(page)).toContain('This license is unknown');
  });

  it('an error keeps everything that was typed, also after a look at another question', async () => {
    const { page, fixture, api } = await show();
    await choose(fixture, 'license');
    await typeLicense(fixture, 'BSD-3-Clause');
    api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('Database is down', 500)));
    await press(fixture, page, 'Save and next');
    expect(clean(page)).toContain('Database is down');
    await press(fixture, page, 'Skip');
    await openRow(fixture, 0);
    expect(heading(page)).toBe('License of ring');
    expect(typedLicense(page)).toBe('BSD-3-Clause');
  });

  it('a newer build is being read: questions stay, a note is shown', async () => {
    const { page } = await show({ release: { reading_newer_build: true } });
    expect(clean(page)).toContain('Reading a newer build');
    expect(rowNames(page)).toHaveLength(3);
  });

  describe('with a lock file that is not read yet', () => {
    const unreadText = "The server hasn't read this lock file yet: src/sensor.lock. Packages can be missing until then.";
    const linkText = 'Change the reader if files remain unread';
    const unread = (questions = [ring, hyper, zlib]) => buildSbomPage({
      questions, packages: rows, unread_lock_files: ['src/sensor.lock'], state: { type: 'ready', open_questions: questions.length, open_questions_can_change: true, all_packages_known: true },
    });
    const notice = (page: ParentNode) => page.querySelector('app-release-sbom-unread-lock-files-notice [role=status]');

    it.each<[string, string[], boolean]>([['an editor', ['editProducts'], true], ['a member who only looks', [], false]])('%s sees the file and that the count can change', async (_name, permissions, seesLink) => {
      const { page } = await show({ permissions, getReleaseSbom: () => of(unread()) });
      expect(clean(notice(page))).toContain(unreadText);
      expect(clean(notice(page)?.querySelector('.mono'))).toBe('src/sensor.lock');
      expect(clean(page)).toContain('3 to fix so far');
      expect(find(notice(page)!, linkText)?.getAttribute('href')).toBe(seesLink ? '/project/acme/sbom' : undefined);
    });

    it('has no notice when all files are read', async () => {
      const { page } = await show();
      expect(notice(page)).toBeNull();
    });

    it('keeps the typed answer and replaces the text in its place when the file is read', async () => {
      const { page, fixture, api, frames } = await show({ getReleaseSbom: () => of(unread()) });
      await choose(fixture, 'license');
      await typeLicense(fixture, 'BSD-3-Clause');
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [ring, hyper, zlib], packages: rows, change_key: 'k3' })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      expect(clean(notice(page))).toBe('The server has now read all lock files.');
      expect(clean(page.querySelector('app-release-sbom-unread-lock-files-notice [aria-hidden=true]'))).toContain(unreadText);
      expect(clean(page)).not.toContain('so far');
      expect(heading(page)).toBe('License of ring');
      expect(typedLicense(page)).toBe('BSD-3-Clause');
    });

    it('does not call the SBOM complete without an open question', async () => {
      const { page, fixture } = await show({ getReleaseSbom: () => of(unread([])) });
      await press(fixture, page, 'To fix');
      expect(clean(page)).toContain('Nothing to fix so far');
      expect(clean(page)).toContain('Packages from unread lock files can still be missing.');
      expect(clean(page)).not.toContain('The SBOM is complete.');
      expect(find(page, 'Publish')?.getAttribute('aria-disabled')).toBe('true');
    });

    it('loads the page again every minute until the file is read', async () => {
      vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
      try {
        const { page, fixture, api } = await show({ getReleaseSbom: () => of(unread()) });
        await vi.advanceTimersByTimeAsync(61_000);
        expect(api.getReleaseSbom).toHaveBeenCalledTimes(2);
        api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ packages: rows })));
        await vi.advanceTimersByTimeAsync(60_000);
        expect(api.getReleaseSbom).toHaveBeenCalledTimes(3);
        await settle(fixture);
        expect(clean(notice(page))).toBe('The server has now read all lock files.');
        await vi.advanceTimersByTimeAsync(180_000);
        expect(api.getReleaseSbom).toHaveBeenCalledTimes(3);
      } finally {
        vi.useRealTimers();
      }
    });

    it('stops the reloads after 10 without a change and in a hidden tab, a live event starts them again', async () => {
      vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
      const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden');
      try {
        const { page, fixture, api, frames } = await show({ getReleaseSbom: () => of(unread()) });
        const requestsAfter = async (minutes: number) => {
          const before = api.getReleaseSbom.mock.calls.length;
          for (let minute = 0; minute < minutes; minute++) {
            await vi.advanceTimersByTimeAsync(60_000);
            await settle(fixture);
          }
          await settle(fixture, 350);
          return api.getReleaseSbom.mock.calls.length - before;
        };
        expect(await requestsAfter(3)).toBe(0);
        visibility.mockReturnValue('visible');
        expect(await requestsAfter(12)).toBeGreaterThan(1);
        expect(await requestsAfter(3)).toBe(0);
        expect(clean(page)).toContain('Updates stopped. The server has not read all lock files yet.');
        frames.next(releaseEvent);
        await settle(fixture, 350);
        expect(clean(page)).not.toContain('Updates stopped.');
        expect(await requestsAfter(1)).toBe(1);
        expect(await requestsAfter(12)).toBeGreaterThan(1);
        await press(fixture, page, 'Retry');
        expect(clean(page)).not.toContain('Updates stopped.');
        expect(await requestsAfter(1)).toBe(1);
      } finally {
        visibility.mockRestore();
        vi.useRealTimers();
      }
    }, 20_000);

    it('loads the whole page when the file is read during the recount after an own answer', async () => {
      const { page, fixture, api, frames } = await show({ getReleaseSbom: () => of(unread()) });
      api.saveAnswers.mockReturnValueOnce(of(buildSaveAnswersReply(unread([hyper, zlib]))));
      await press(fixture, page, 'Save and next');
      api.getRelease.mockReturnValue(of(buildReleaseSummary({ id: 'r1', version: '2.4.0', state: { type: 'ready', open_questions: 2, open_questions_can_change: false, all_packages_known: true } })));
      frames.next(releaseEvent);
      await settle(fixture, 1400);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(2);
    });
  });

  it('a late answer of an older request never replaces a saved one', async () => {
    const late = new Subject<ReleaseSbomResponse>();
    const { page, fixture, api, frames } = await show();
    api.getReleaseSbom.mockReturnValueOnce(late);
    frames.next(releaseEvent);
    await settle(fixture, 350);
    await press(fixture, page, 'Save and next');
    late.next(buildSbomPage({ questions: [ring, hyper, zlib], packages: rows }));
    late.complete();
    fixture.detectChanges();
    expect(rowNames(page)).toEqual(['hyper', 'zlib']);
  });

  it('reloads after a live change of this release only', async () => {
    const { fixture, api, frames } = await show();
    frames.next({ ...releaseEvent, content: { release: 'other' } });
    await settle(fixture, 350);
    expect(api.getReleaseSbom).toHaveBeenCalledTimes(1);
    frames.next(releaseEvent);
    await settle(fixture, 350);
    expect(api.getReleaseSbom).toHaveBeenCalledTimes(2);
  });

  it('files are being read again until the server says that it finished', async () => {
    const { page, fixture, api, frames } = await show({ questions: [firstFile, secondFile, ring] });
    const answerWith = (questions: OpenQuestion[], packages_being_read: boolean) =>
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions, packages: rows, packages_being_read })));
    const secondLines = () => [...page.querySelectorAll('app-open-question-list .second-line')].map(clean);
    await openRow(fixture, 1);
    await choose(fixture, 'choose_columns');
    answerWith([firstFile, secondFile, ring], true);
    await press(fixture, page, 'Save and next');
    expect(secondLines()).toEqual(['Suggestion: MIT · 0.17.8', 'Being read again · 2.4.0', 'Being read again · 2.4.0']);
    expect(heading(page)).toBe('License of ring');
    answerWith([{ ...firstFile, kind: { type: 'failed_lock_file', error: "Can't read lines: 3" } }, ring], false);
    frames.next(releaseEvent);
    await settle(fixture, 350);
    expect(secondLines()).toEqual(['Suggestion: MIT · 0.17.8', 'a.lock, not fully read · 2.4.0']);
    expect(clean(page)).not.toContain('Another person');
  });

  it('offers all packages while the last open question is being read again', async () => {
    const { page, fixture, api } = await show({ questions: [firstFile] });
    await choose(fixture, 'choose_columns');
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [firstFile], packages: rows, packages_being_read: true })));
    await press(fixture, page, 'Save');
    const message = page.querySelector('gr-list-detail-layout gr-empty-state')!;
    expect(clean(message)).toContain('The file is being read again');
    expect(clean(page.querySelector('app-release-sbom-publish-dialog'))).toContain('Packages still load.');
    await press(fixture, message, 'All packages');
    expect(page.querySelector('app-all-packages')).not.toBeNull();
  });

  it('replaces the last open question when its file is being read again and lets the user open it', async () => {
    const { page, fixture, api, frames } = await show({ questions: [firstFile] });
    const readAgain = () => {
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [firstFile], packages: rows, packages_being_read: true })));
      frames.next(releaseEvent);
      return settle(fixture, 350);
    };
    await readAgain();
    expect(clean(page.querySelector('gr-list-detail-layout gr-empty-state'))).toContain('The file is being read again');
    await openRow(fixture, 0);
    expect(heading(page)).toBe('Contents of a.lock');
    await readAgain();
    expect(heading(page)).toBe('Contents of a.lock');
  });

  it('keeps the typed answer of the last open question while its file is being read again', async () => {
    const { page, fixture, api, frames } = await show({ questions: [firstFile] });
    await choose(fixture, 'choose_columns');
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [firstFile], packages: rows, packages_being_read: true })));
    frames.next(releaseEvent);
    await settle(fixture, 350);
    expect(heading(page)).toBe('Contents of a.lock');
  });

  it('Change that reader shows the result of the columns of that reader', async () => {
    const saved: TextLockReadSettings = { separator: 'whitespace', columns: ['version', 'name'] };
    const { page, fixture, api } = await show({ questions: [firstFile], readers: [{ id: 'p7', name: 'Acme columns', file_pattern: 'a.lock', managed: false, is_wasm: false, built_in: false, settings: saved }] });
    await choose(fixture, 'choose_columns');
    expect(clean(page)).toContain('214 packages found, every line read');
    await press(fixture, page, 'Change that reader');
    expect(api.previewLockFile).toHaveBeenLastCalledWith('r1', expect.objectContaining({ settings: saved }));
    expect(clean(page)).toContain('1 package found, line 1 not read');
    expect(api.previewLockFile).toHaveBeenCalledTimes(2);
  });

  it('a reader of the server does not stand in the way of a reader of the project', async () => {
    const builtIn: LockFileParser = { id: null, name: 'Cargo', file_pattern: 'a.lock', managed: false, is_wasm: true, built_in: true };
    const { page, fixture } = await show({ questions: [firstFile], readers: [builtIn] });
    await choose(fixture, 'upload_reader');
    expect(clean(page)).not.toContain('Already read by Cargo');
  });

  it('a file that is no program is named without loading the page again', async () => {
    const { page, fixture, api } = await show({ questions: [firstFile] });
    await choose(fixture, 'upload_reader');
    const chooser = page.querySelector<HTMLInputElement>('app-file-chooser input[type=file]')!;
    Object.defineProperty(chooser, 'files', { value: [new File(['PK'], 'reader.wasm')], configurable: true });
    chooser.dispatchEvent(new Event('change'));
    await settle(fixture);
    await press(fixture, page, 'Save');
    await settle(fixture);
    expect(clean(page.querySelector('app-package-question-step [role=alert]'))).toBe('This is not a WebAssembly program.');
    expect(clean(page)).toContain('reader.wasm');
    expect(api.createLockFileParser).not.toHaveBeenCalled();
    expect(api.getReleaseSbom).toHaveBeenCalledTimes(1);
  });

  it('the last added package can be removed', async () => {
    const added = buildOpenQuestion({
      package: 'gateway@2.4.0', kind: { type: 'added_packages_need_review' }, field: 'added_packages', question: 'inside',
      suggestions: [{ value: '[{"name":"zlib","version":"1.3"}]', found_in: 'earlier answer', invalid_spdx_expression: false }],
    });
    const { page, fixture, api, notify } = await show({ questions: [added] });
    await choose(fixture, 'packages');
    await press(fixture, page, 'Remove zlib');
    expect(page.querySelectorAll('app-manual-package-list [role=group]')).toHaveLength(0);
    expect(clean(document.activeElement)).toContain('Add package');
    api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
    await press(fixture, page, 'Save');
    expect(api.saveAnswers.mock.calls[0]?.[1].answers).toEqual([{ package: 'gateway@2.4.0', field: 'added_packages', question: 'inside', value: [] }]);
    expect(notify.successWithUndo.mock.calls[0][0]).toBe('Saved: No packages');
  });

  it('typed packages get a checked license and a creator', async () => {
    const source = buildOpenQuestion({ package: 'gateway@2.4.0', kind: { type: 'source_unavailable' }, field: 'contents', question: 'source' });
    const { page, fixture, api } = await show({ questions: [source] });
    await choose(fixture, 'packages');
    const field = (label: string) => `#${[...page.querySelectorAll('app-manual-package-list label')].find((element) => clean(element) === label)!.getAttribute('for')}`;
    await type(fixture, field('Name'), 'zlib');
    await type(fixture, field('Version'), '1.3');
    await type(fixture, field('Creator'), 'Jean-loup Gailly');
    await typeLicense(fixture, 'Zli');
    await press(fixture, page, 'Save');
    expect(clean(page)).toContain('Enter a known license for zlib');
    expect(api.saveAnswers).not.toHaveBeenCalled();
    await typeLicense(fixture, 'zlib');
    await press(fixture, page, 'Save');
    expect(clean(page)).toContain('Enter a website or an email address for the creator of zlib');
    expect(api.saveAnswers).not.toHaveBeenCalled();
    expect(page.querySelector<HTMLInputElement>(field('Creator'))!.value).toBe('Jean-loup Gailly');
    await type(fixture, field('Website or email of the creator'), 'https://zlib.net');
    api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
    await press(fixture, page, 'Save');
    expect(api.saveAnswers.mock.calls[0]?.[1].answers[0].value).toEqual({ packages: [{ name: 'zlib', version: '1.3', license: 'Zlib', author: 'Jean-loup Gailly <https://zlib.net>' }] });
  });

  it('a save that fails after another question was opened is named', async () => {
    const { page, fixture, api, notify } = await show();
    const failures: [ApiError, () => void][] = [
      [new ApiError('Database is down', 500), () => expect(notify.failure).toHaveBeenLastCalledWith('Failed to save the answer for ring', expect.objectContaining({ message: 'Database is down' }))],
      [new ApiError('This license is unknown', 400), () => expect(notify.failure).toHaveBeenLastCalledWith('Failed to save the answer for ring', expect.objectContaining({ message: 'This license is unknown' }))],
      [new ApiError('The release was changed', 409), () => expect(notify.notice).toHaveBeenLastCalledWith('ring: Another person answered this question. The answer is ISC.')],
    ];
    for (const [error, expectShown] of failures) {
      const reply = new Subject<SaveAnswersResponse>();
      api.saveAnswers.mockReturnValueOnce(reply);
      await openRow(fixture, 0);
      await press(fixture, page, 'Save and next');
      await openRow(fixture, 2);
      if (error.status === 409) {
        api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [hyper, zlib], packages: [buildPackageRow('ring@0.17.8', { license: 'ISC' }), ...rows.slice(2)] })));
      }
      reply.error(error);
      await settle(fixture);
      expectShown();
      expect(heading(page)).toBe('License of zlib');
    }
  });

  describe('after an own save', () => {
    const summary = (open_questions: number, fields: Partial<ReleaseSummary> = {}) =>
      of(buildReleaseSummary({ id: 'r1', version: '2.4.0', state: { type: 'ready', open_questions, open_questions_can_change: false, all_packages_known: true }, ...fields }));

    async function saveFirst() {
      const context = await show();
      await press(context.fixture, context.page, 'Save and next');
      return context;
    }

    afterEach(() => vi.restoreAllMocks());

    it('its recount loads only the small summary', async () => {
      const { page, fixture, api, frames } = await saveFirst();
      api.getRelease.mockReturnValue(summary(2, { changed_since_published: true }));
      frames.next(releaseEvent);
      frames.next(releaseEvent);
      await settle(fixture, 1100);
      expect(api.getRelease).toHaveBeenCalledTimes(2);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(1);
      expect(api.getTaskProducts).toHaveBeenCalledTimes(1);
      expect(rowNames(page)).toEqual(['hyper', 'zlib']);
      frames.next(releaseEvent);
      await settle(fixture, 350);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(2);
    });

    it('its recount shows that the published version is outdated', async () => {
      const { fixture, api, frames, page } = await show({ release: { published: { document_version: 1, published_at: '2026-12-12T10:00:00', open_questions: 0 }, changed_since_published: false } });
      expect(find(page, 'Publish update')).toBeUndefined();
      await press(fixture, page, 'All packages');
      await press(fixture, page, 'Change Name');
      api.saveAnswers.mockReturnValueOnce(of(savedPage([ring, hyper, zlib])));
      await press(fixture, page, 'Save');
      api.getRelease.mockReturnValue(summary(3, { published: { document_version: 1, published_at: '2026-12-12T10:00:00', open_questions: 0 }, changed_since_published: true }));
      frames.next(releaseEvent);
      await settle(fixture, 1100);
      expect(find(page, 'Publish update')).toBeDefined();
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(1);
    });

    it.each([
      ['the count', { open_questions: 3, all_packages_known: true }],
      ['the unknown packages', { open_questions: 2, all_packages_known: false }],
    ])('waits for the recount and reloads when %s stay different', async (_, values) => {
      const { fixture, api, frames } = await saveFirst();
      api.getRelease.mockReturnValue(summary(0, { state: { type: 'ready', open_questions_can_change: false, ...values } }));
      frames.next(releaseEvent);
      await settle(fixture, 1100);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(1);
      const later = Date.now() + 10_000;
      vi.spyOn(Date, 'now').mockReturnValue(later);
      await settle(fixture, 1400);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(2);
    });

    it('a newer build is loaded', async () => {
      const { fixture, api, frames } = await saveFirst();
      api.getRelease.mockReturnValue(summary(2, { evaluation: 'e2' }));
      frames.next(releaseEvent);
      await settle(fixture, 1400);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(2);
    });

    it('answers of another person come with the complete reply', async () => {
      const { fixture, api, page } = await show();
      const packages = rows.filter(({ id }) => id !== 'hyper@1.4.0').map((row) => (row.id === 'zlib@1.3' ? { ...row, license: 'Zlib' } : row));
      api.saveAnswers.mockReturnValueOnce(of(buildSaveAnswersReply({ questions: [], packages, roots: ['zlib@1.3'], all_packages_returned: true })));
      await press(fixture, page, 'Save and next');
      await press(fixture, page, 'All packages');
      expect(clean(page.querySelector('app-all-packages'))).toContain('Zlib');
      expect(clean(page.querySelector('app-all-packages'))).not.toContain('hyper');
      await settle(fixture, 350);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(2);
    });

    it('a failed request of the summary loads the whole release', async () => {
      const { fixture, api, frames } = await saveFirst();
      api.getRelease.mockReturnValueOnce(throwError(() => new ApiError('Offline', 0)));
      frames.next(releaseEvent);
      await settle(fixture, 1400);
      expect(api.getRelease).toHaveBeenCalledTimes(3);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(2);
    });
  });

  describe('changes shortly after each other', () => {
    it('the second save sends the key of the first reply', async () => {
      const { page, fixture, api } = await show();
      await press(fixture, page, 'Save and next');
      api.saveAnswers.mockReturnValueOnce(of(savedPage([zlib], [], 'g2', 'k3')));
      await press(fixture, page, 'Save and next');
      expect(api.saveAnswers.mock.calls.map(([, { change_key: key }]) => key)).toEqual(['k1', 'k2']);
      expect(rowNames(page)).toEqual(['zlib']);
    });

    it('Undo from the toast after another save sends the key of the newest reply', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      api.saveAnswers.mockReturnValueOnce(of(savedPage([zlib], [], 'g2', 'k3')));
      await press(fixture, page, 'Save and next');
      api.undoAnswers.mockReturnValueOnce(of(savedPage([ring, zlib], [], 'g3', 'k4')));
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(api.undoAnswers).toHaveBeenCalledExactlyOnceWith('r1', 'g1', { evaluation: 'e1', change_key: 'k3' });
      expect(rowNames(page)).toEqual(['ring', 'zlib']);
      expect(clean(page)).not.toContain('Another person');
      await press(fixture, page, 'Save and next');
      expect(api.saveAnswers.mock.calls[2][1].change_key).toBe('k4');
    });

    it('a refused Undo shows the newest state and offers Undo again', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      api.undoAnswers.mockReturnValueOnce(throwError(() => new ApiError('Load the page again', 409, 'release_changed_meanwhile')));
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e2', change_key: 'k5', questions: [hyper], packages: rows })));
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(rowNames(page)).toEqual(['hyper']);
      expect(notify.failure).not.toHaveBeenCalled();
      notify.noticeWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(api.undoAnswers).toHaveBeenLastCalledWith('r1', 'g1', { evaluation: 'e2', change_key: 'k5' });
      expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
    });

    it('a refused Undo offers Undo again when the page fails to load after it', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      api.undoAnswers.mockReturnValueOnce(throwError(() => new ApiError('Load the page again', 409, 'release_changed_meanwhile')));
      api.getReleaseSbom.mockReturnValueOnce(throwError(() => new ApiError('The server is offline', 0)));
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(notify.failure).not.toHaveBeenCalled();
      expect(notify.noticeWithUndo).toHaveBeenCalledExactlyOnceWith('Another person or a newer build changed this release. The answer did not change. Undo again.', expect.any(Function));
      notify.noticeWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
    });

    it('an Undo without a connection says so and offers Undo again', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      api.undoAnswers.mockReturnValueOnce(throwError(() => new ApiError('Connection to the server failed.', 0)));
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(notify.failure).not.toHaveBeenCalled();
      expect(notify.noticeWithUndo).toHaveBeenCalledExactlyOnceWith('Connection to the server failed.', expect.any(Function));
      notify.noticeWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
    });

    it('an Undo refused by a busy server names the wait time and offers Undo again', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      api.undoAnswers.mockReturnValueOnce(throwError(() => new ApiError('The server is busy. Try again in 5 seconds.', 503, undefined, 5)));
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(notify.failure).not.toHaveBeenCalled();
      expect(notify.noticeWithUndo).toHaveBeenCalledExactlyOnceWith('The server is busy. Try again in 5 seconds.', expect.any(Function));
      notify.noticeWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
    });

    it('an Undo does not open a question that has a newer answer', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      api.undoAnswers.mockReturnValueOnce(of(savedPage([hyper, zlib], [buildPackageRow('ring@0.17.8', { license: 'ISC' })], 'g9', 'k9')));
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(heading(page)).toBe('License of hyper');
      expect(notify.notice).toHaveBeenCalledExactlyOnceWith('ring: This question is no longer open. The answer is ISC.');
    });

    it('an Undo of several answers returns to the first question that is open again', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Accept 2 suggestions');
      api.saveAnswers.mockReturnValueOnce(of(savedPage([zlib])));
      await press(fixture, dialog()!, 'Accept 2');
      api.undoAnswers.mockReturnValueOnce(of(savedPage([hyper, zlib], [], 'g9', 'k9')));
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(clean(document.activeElement)).toContain('hyper');
      expect(notify.notice).not.toHaveBeenCalled();
    });

    const alreadyUndone = () => throwError(() => new ApiError('These answers were already undone.', 409, 'answers_already_undone'));

    it.each([0, 500, 502, 504])('an Undo that arrived although its reply was lost with status %i is finished by the next click', async (status) => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      api.undoAnswers.mockReturnValueOnce(throwError(() => new ApiError('No reply', status))).mockImplementationOnce(alreadyUndone);
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      notify.noticeWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(notify.failure).not.toHaveBeenCalled();
      expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
      expect(heading(page)).toBe('License of ring');
    });

    it('an Undo of accepted suggestions is finished by the next click after a lost reply', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Accept 2 suggestions');
      api.saveAnswers.mockReturnValueOnce(of(savedPage([zlib])));
      await press(fixture, dialog()!, 'Accept 2');
      expect(notify.successWithUndo.mock.calls[0][0]).toBe('Saved: 2 licenses');
      expect(rowNames(page)).toEqual(['zlib']);
      api.undoAnswers.mockReturnValueOnce(throwError(() => new ApiError('No reply', 0))).mockImplementationOnce(alreadyUndone);
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      notify.noticeWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(notify.failure).not.toHaveBeenCalled();
      expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
    });

    it('an Undo with a lost reply is finished in Changes', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      api.undoAnswers.mockReturnValueOnce(throwError(() => new ApiError('No reply', 0))).mockImplementationOnce(alreadyUndone);
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      await clickReleaseMenuEntry(fixture, page, 'Changes (1)');
      await press(fixture, dialog()!, 'Undo License: MIT, ring');
      expect(notify.success).toHaveBeenCalledWith('Undone');
      expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
    });

    it('an answer that another person undid is named', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      api.undoAnswers.mockReturnValueOnce(throwError(() => new ApiError('These answers were already undone.', 409, 'answers_already_undone')));
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture);
      expect(notify.failure).toHaveBeenCalledTimes(1);
    });

    it('a save while a page loads keeps its answer and loads the page once more', async () => {
      const { page, fixture, api, frames } = await show();
      const early = new Subject<ReleaseSbomResponse>();
      api.getReleaseSbom.mockReturnValueOnce(early);
      frames.next(releaseEvent);
      await settle(fixture, 350);
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [hyper], packages: rows, change_key: 'k3' })));
      await press(fixture, page, 'Save and next');
      early.next(buildSbomPage({ questions: [ring, hyper, zlib], packages: rows, change_key: 'k0' }));
      early.complete();
      await settle(fixture, 350);
      expect(rowNames(page)).toEqual(['hyper']);
      expect(clean(page)).not.toContain('Another person');
      await press(fixture, page, 'Save');
      expect(api.saveAnswers.mock.calls[1][1].change_key).toBe('k3');
    });

    it('a page that arrives before the reply of a save is not lost', async () => {
      const { page, fixture, api, frames } = await show();
      const early = new Subject<ReleaseSbomResponse>();
      const reply = new Subject<SaveAnswersResponse>();
      api.getReleaseSbom.mockReturnValueOnce(early);
      frames.next(releaseEvent);
      await settle(fixture, 350);
      api.saveAnswers.mockReturnValueOnce(reply);
      await press(fixture, page, 'Save and next');
      early.next(buildSbomPage({ questions: [ring, hyper], packages: rows, change_key: 'k2' }));
      early.complete();
      await settle(fixture);
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [hyper], packages: rows, change_key: 'k3' })));
      reply.next(savedPage([hyper, zlib]));
      await settle(fixture, 350);
      expect(rowNames(page)).toEqual(['hyper']);
      expect(clean(page)).not.toContain('Another person');
      await press(fixture, page, 'Save');
      expect(api.saveAnswers.mock.calls[1][1].change_key).toBe('k3');
    });

    it('publishing after an own change of the manufacturer loads the page first', async () => {
      const { page, fixture, api } = await show({ questions: [] });
      await press(fixture, page, 'Publish');
      api.saveManufacturer.mockImplementation((_project, changes) => {
        const saved = of<ManufacturerResponse>({ managed: false, ...changes });
        api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ packages: rows, change_key: 'k2' })));
        api.getManufacturer.mockReturnValue(saved);
        return saved;
      });
      await type(fixture, '#publish-contact', 'info@acme.example');
      await press(fixture, dialog()!, 'Publish');
      expect(api.saveManufacturer).toHaveBeenCalledExactlyOnceWith('acme', { name: 'Acme GmbH', contact: 'info@acme.example' });
      expect(api.publishReleaseSbom).toHaveBeenCalledExactlyOnceWith('r1', { reason: null, commit: '3f9c1aa', evaluation: 'e1', change_key: 'k2' });
    });

    it('a refused publishing loads the page, the second click publishes with the new key', async () => {
      const { page, fixture, api } = await show({ questions: [] });
      api.getManufacturer.mockReturnValue(of({ name: 'Acme GmbH', contact: 'https://acme.example', managed: false }));
      await press(fixture, page, 'Publish');
      api.publishReleaseSbom.mockReturnValueOnce(throwError(() => new ApiError('Changed', 409, 'release_changed_meanwhile')));
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ packages: rows, change_key: 'k6' })));
      await press(fixture, dialog()!, 'Publish');
      expect(clean(dialog())).toContain('Another person or a newer build changed this release.');
      await press(fixture, dialog()!, 'Publish');
      expect(api.publishReleaseSbom.mock.calls[1][1].change_key).toBe('k6');
      expect(dialog()).toBeNull();
    });
  });

  describe('publishing only what the dialog has shown', () => {
    const changedText = 'Another person or a newer build changed this release. Check the values and publish again.';
    const maker = (name: string, contact: string | null = 'https://acme.example') => of({ name, contact, managed: false });
    const refusal = () => throwError(() => new ApiError('Changed', 409, 'release_changed_meanwhile'));
    const relicensed = rows.map((row) => ({ ...row, license: 'GPL-3.0-only' }));

    async function openDialog(contact?: string | null) {
      const context = await show({ questions: [] });
      const { api, fixture, page } = context;
      api.getManufacturer.mockReturnValue(maker('Acme GmbH', contact));
      await press(fixture, page, 'Publish');
      const answerLikeTheServer = (change_key: string, packages = rows) => {
        api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ packages, change_key })));
        api.publishReleaseSbom.mockImplementation((_release, request) => (request.change_key === change_key ? of(buildPublishedSbomVersion()) : refusal()));
      };
      const sentKeys = () => api.publishReleaseSbom.mock.calls.map(([, { change_key }]) => change_key);
      return { ...context, answerLikeTheServer, sentKeys };
    }

    it('a refusal shows the manufacturer that another person entered', async () => {
      const { fixture, api, answerLikeTheServer, sentKeys } = await openDialog();
      api.getManufacturer.mockReturnValue(maker('Other Ltd'));
      answerLikeTheServer('k6');
      await press(fixture, dialog()!, 'Publish');
      expect(clean(dialog())).toContain(changedText);
      expect(clean(dialog())).toContain('Other Ltd');
      await press(fixture, dialog()!, 'Publish');
      expect(sentKeys()).toEqual(['k1', 'k6']);
      expect(dialog()).toBeNull();
    });

    it('a page that loads while the dialog is open is not published unseen', async () => {
      const { fixture, frames, answerLikeTheServer, sentKeys } = await openDialog();
      answerLikeTheServer('k6', relicensed);
      frames.next(releaseEvent);
      await settle(fixture, 350);
      await press(fixture, dialog()!, 'Publish');
      expect(sentKeys()).toEqual(['k1']);
      expect(clean(dialog())).toContain(changedText);
      await press(fixture, dialog()!, 'Publish');
      expect(sentKeys()).toEqual(['k1', 'k6']);
    });

    it('a failed load after a refusal keeps the old key', async () => {
      const { fixture, api, answerLikeTheServer, sentKeys } = await openDialog();
      api.publishReleaseSbom.mockImplementationOnce(() => {
        answerLikeTheServer('k6');
        api.getReleaseSbom.mockReturnValueOnce(throwError(() => new ApiError('Offline', 0)));
        return refusal();
      });
      await press(fixture, dialog()!, 'Publish');
      expect(clean(dialog())).toContain('Offline');
      expect(clean(dialog())).not.toContain(changedText);
      await press(fixture, dialog()!, 'Publish');
      expect(sentKeys()).toEqual(['k1', 'k1']);
      await press(fixture, dialog()!, 'Publish');
      expect(sentKeys()).toEqual(['k1', 'k1', 'k6']);
    });

    it.each<[string, string, PackageRow[]]>([
      ['a license', 'k6', relicensed],
      ['a value that the page does not show', 'k6', rows],
    ])('saving the manufacturer does not publish %s that changed before', async (_name, key, packages) => {
      const { fixture, api, answerLikeTheServer, sentKeys } = await openDialog(null);
      answerLikeTheServer(key, packages);
      await type(fixture, '#publish-contact', 'info@acme.example');
      await press(fixture, dialog()!, 'Publish');
      expect(sentKeys()).toEqual([]);
      expect(api.saveManufacturer).not.toHaveBeenCalled();
      expect(clean(dialog())).toContain(changedText);
      expect(document.querySelector<HTMLInputElement>('#publish-contact')!.value).toBe('info@acme.example');
    });

    it('saving the manufacturer does not publish a license that changed at the same time', async () => {
      const { fixture, api, answerLikeTheServer, sentKeys } = await openDialog(null);
      api.saveManufacturer.mockImplementation((_project, changes) => {
        api.getManufacturer.mockReturnValue(maker('Acme GmbH', 'info@acme.example'));
        answerLikeTheServer('k6', relicensed);
        return of({ managed: false, ...changes });
      });
      await type(fixture, '#publish-contact', 'info@acme.example');
      await press(fixture, dialog()!, 'Publish');
      expect(sentKeys()).toEqual([]);
      expect(clean(dialog())).toContain(changedText);
      expect(clean(dialog())).toContain('Acme GmbH, info@acme.example');
      await press(fixture, dialog()!, 'Publish');
      expect(api.saveManufacturer).toHaveBeenCalledTimes(1);
      expect(sentKeys()).toEqual(['k6']);
    });

    it('an own save that ends after the dialog opened is no change of another person', async () => {
      const { page, fixture, api } = await show({ questions: [ring] });
      api.getManufacturer.mockReturnValue(maker('Acme GmbH'));
      const reply = new Subject<SaveAnswersResponse>();
      api.saveAnswers.mockReturnValueOnce(reply);
      await press(fixture, page, 'Save');
      await press(fixture, page, 'Publish');
      reply.next(savedPage([]));
      await settle(fixture);
      await press(fixture, dialog()!, 'Publish');
      expect(api.publishReleaseSbom.mock.calls.map(([, { change_key }]) => change_key)).toEqual(['k2']);
    });

    it.each(['getLockFileParsers', 'getCustomLicenses'] as const)('a refusal shows the newest state when %s fails', async (request) => {
      const { fixture, api, answerLikeTheServer, sentKeys } = await openDialog();
      api[request].mockReturnValue(throwError(() => new ApiError('Broken', 500)) as never);
      api.getManufacturer.mockReturnValue(maker('Other Ltd'));
      answerLikeTheServer('k6');
      await press(fixture, dialog()!, 'Publish');
      expect(clean(dialog())).toContain('Other Ltd');
      await press(fixture, dialog()!, 'Publish');
      expect(sentKeys()).toEqual(['k1', 'k6']);
    });

    describe('values next to the SBOM page', () => {
      const productNamed = (name: string) => of({ products: [buildProduct({ id: 'p1', name, releases: [buildReleaseSummary({ id: 'r1', version: '2.4.0' })] })], building_tags: [] });

      async function saveAfterRename() {
        const context = await show({ questions: [ring] });
        const { page, fixture, api } = context;
        api.getManufacturer.mockReturnValue(maker('Acme GmbH'));
        api.getTaskProducts.mockReturnValue(productNamed('renamed'));
        api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ packages: rows, change_key: 'k7' })));
        api.saveAnswers.mockReturnValueOnce(of(buildSaveAnswersReply({ questions: [], packages: rows, change_key: 'k7', all_packages_returned: true })));
        api.publishReleaseSbom.mockImplementation((_release, { change_key }) => (change_key === 'k7' ? of(buildPublishedSbomVersion()) : refusal()));
        await press(fixture, page, 'Save');
        return { ...context, sentKeys: () => api.publishReleaseSbom.mock.calls.map(([, { change_key }]) => change_key) };
      }

      it('a product name changed by another person appears after an own save', async () => {
        const { page, fixture, sentKeys } = await saveAfterRename();
        await settle(fixture, 350);
        await press(fixture, page, 'Publish');
        expect(clean(dialog())).toContain('renamed 2.4.0');
        await press(fixture, dialog()!, 'Publish');
        expect(sentKeys()).toEqual(['k7']);
      });

      it('a product name changed by another person is not published before the dialog shows it', async () => {
        const { page, fixture, sentKeys } = await saveAfterRename();
        await press(fixture, page, 'Publish');
        expect(clean(dialog())).toContain('gateway 2.4.0');
        await press(fixture, dialog()!, 'Publish');
        expect(clean(dialog())).toContain(changedText);
        expect(clean(dialog())).toContain('renamed 2.4.0');
        await press(fixture, dialog()!, 'Publish');
        expect(sentKeys()).toEqual(['k1', 'k7']);
      });

      it('the product name is never older than the change key', async () => {
        const answer = new Subject<ReleaseSbomResponse>();
        const { page, fixture, api } = setup({ getReleaseSbom: () => answer });
        await settle(fixture);
        api.getTaskProducts.mockReturnValue(productNamed('renamed'));
        answer.next(buildSbomPage({ packages: rows, change_key: 'k7' }));
        answer.complete();
        await settle(fixture);
        await press(fixture, page, 'Publish');
        expect(clean(dialog())).toContain('renamed 2.4.0');
      });

      it.each<[string, (api: ReturnType<typeof setup>['api']) => void]>([
        ['contact', (api) => api.getManufacturer.mockReturnValue(maker('Acme GmbH', 'other@acme.example'))],
        ['signing cache', (api) => api.getManufacturer.mockReturnValue(of({ name: 'Acme GmbH', contact: 'info@acme.example', signing_cache: 'main', managed: false }))],
        ['product name', (api) => api.getTaskProducts.mockReturnValue(productNamed('renamed'))],
        ['release version', (api) => api.getRelease.mockReturnValue(of(buildReleaseSummary({ id: 'r1', version: '2.4.1' })))],
        ['published version', (api) => api.getRelease.mockReturnValue(of(buildReleaseSummary({ id: 'r1', version: '2.4.0', published: { document_version: 4, published_at: '2026-12-12T10:00:00', open_questions: 0 }, changed_since_published: true })))],
      ])('saving the manufacturer does not publish a %s that changed at the same time', async (_name, changeByAnotherPerson) => {
        const { fixture, api, answerLikeTheServer, sentKeys } = await openDialog(null);
        api.saveManufacturer.mockImplementation((_project, changes) => {
          api.getManufacturer.mockReturnValue(maker('Acme GmbH', 'info@acme.example'));
          changeByAnotherPerson(api);
          answerLikeTheServer('k6');
          return of({ managed: false, ...changes });
        });
        await type(fixture, '#publish-contact', 'info@acme.example');
        await press(fixture, dialog()!, 'Publish');
        expect(sentKeys()).toEqual([]);
        expect(clean(dialog())).toContain(changedText);
      });
    });
  });

  describe('lock file readers after Undo', () => {
    const reader: LockFileParser = { id: 'p7', name: 'Columns of a.lock', file_pattern: 'a.lock', managed: false, is_wasm: false, built_in: false, settings: columns };

    async function saveReader() {
      const context = await show({ questions: [firstFile, secondFile] });
      const { page, fixture, api } = context;
      await choose(fixture, 'choose_columns');
      api.getLockFileParsers.mockReturnValue(of([reader]));
      await press(fixture, page, 'Save and next');
      expect(api.createLockFileParser).toHaveBeenCalledTimes(1);
      api.getLockFileParsers.mockReturnValue(of([]));
      return context;
    }

    it('a deleted reader is not offered any more', async () => {
      const { page, fixture, api, notify } = await saveReader();
      await openRow(fixture, 0);
      await choose(fixture, 'choose_columns');
      expect(clean(page.querySelector('app-package-question-step'))).toContain('Already read by Columns of a.lock');
      notify.successWithUndo.mock.calls.at(-1)![1]();
      await settle(fixture);
      expect(api.deleteLockFileParser).toHaveBeenCalledTimes(1);
      await choose(fixture, 'choose_columns');
      expect(clean(page.querySelector('app-package-question-step'))).not.toContain('Already read by');
    });

    it('Undo after the page is left deletes the reader', async () => {
      const { fixture, api, notify } = await saveReader();
      fixture.destroy();
      notify.successWithUndo.mock.calls.at(-1)![1]();
      await wait();
      expect(api.deleteLockFileParser).toHaveBeenCalledExactlyOnceWith('acme', 'p7');
      expect(notify.success).toHaveBeenCalledExactlyOnceWith('Undone');
    });
  });

  it('a remembered click on Save and next is forgotten when the page asks about leaving', async () => {
    TestBed.overrideProvider(ConfirmService, { useFactory: () => new ConfirmService(), deps: [] });
    const lists = provideDelayedLicenseLists();
    const { page, fixture, api } = await show({ questions: [zlib, hyper] });
    await choose(fixture, 'license');
    await type(fixture, 'app-spdx-license-search-box input', 'ISC');
    await press(fixture, page, 'Save and next');
    expect(find(page, 'Save and next')!.getAttribute('aria-busy')).toBe('true');
    const left = vi.fn();
    (fixture.componentInstance.canDeactivate() as Observable<boolean>).subscribe(left);
    await settle(fixture);
    lists.arrive();
    await settle(fixture);
    expect(api.saveAnswers).not.toHaveBeenCalled();
    TestBed.inject(ConfirmService).pending()!.settle(null);
    await settle(fixture);
    expect(left).toHaveBeenCalledExactlyOnceWith(false);
    expect(api.saveAnswers).not.toHaveBeenCalled();
    await press(fixture, page, 'Save and next');
    expect(api.saveAnswers).toHaveBeenCalledTimes(1);
  });

  describe('a newer build while an answer is typed', () => {
    const newerRing = { ...ring, package: 'ring@0.17.9' };
    const newerRows = rows.map((row) => (row.id === 'ring@0.17.8' ? buildPackageRow('ring@0.17.9') : row));
    const newerPage = (questions: OpenQuestion[], packages = newerRows) => of(buildSbomPage({ evaluation: 'e2', change_key: 'k5', questions, packages }));
    const refusal = () => throwError(() => new ApiError('Load the page again', 409, 'release_changed_meanwhile'));

    async function typeAnswer(questions?: OpenQuestion[]) {
      const context = await show({ questions });
      await choose(context.fixture, 'license');
      await typeLicense(context.fixture, 'ISC');
      return context;
    }

    it('a refused save moves the answer to the newer version of the package', async () => {
      const { page, fixture, api } = await typeAnswer();
      api.saveAnswers.mockReturnValueOnce(refusal());
      api.getReleaseSbom.mockReturnValue(newerPage([newerRing, hyper]));
      await press(fixture, page, 'Save and next');
      expect(heading(page)).toBe('License of ring');
      expect(typedLicense(page)).toBe('ISC');
      expect(clean(page)).toContain('Another person or a newer build changed this question.');
      expect(clean(page)).not.toContain('Another person answered');
      expect(fixture.componentInstance.canDeactivate()).not.toBe(true);
      await press(fixture, page, 'Save and next');
      expect(api.saveAnswers.mock.calls[1][1]).toMatchObject({ evaluation: 'e2', answers: [{ package: 'ring@0.17.9', field: 'license', value: 'ISC' }] });
    });

    it('a page that loads before the save moves the answer too', async () => {
      const { page, fixture, api, frames } = await typeAnswer();
      api.getReleaseSbom.mockReturnValue(newerPage([newerRing, hyper]));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      expect(typedLicense(page)).toBe('ISC');
      await press(fixture, page, 'Save and next');
      expect(api.saveAnswers.mock.calls[0][1]).toMatchObject({ evaluation: 'e2', answers: [{ package: 'ring@0.17.9', value: 'ISC' }] });
    });

    it('an answer waits until the packages of the newer build are read', async () => {
      const { page, fixture, api, frames } = await typeAnswer();
      for (const reply of [of(buildSbomPage({ evaluation: 'e2', state: { type: 'reading', done: 0, total: 9 } })), of(buildSbomPage({ evaluation: 'e2', packages_being_read: true, questions: [hyper], packages: newerRows })), newerPage([newerRing, hyper])]) {
        api.getReleaseSbom.mockReturnValue(reply);
        frames.next(releaseEvent);
        await settle(fixture, 350);
        expect(fixture.componentInstance.canDeactivate()).not.toBe(true);
      }
      expect(heading(page)).toBe('License of ring');
      expect(typedLicense(page)).toBe('ISC');
      await press(fixture, page, 'Save and next');
      expect(api.saveAnswers.mock.calls[0][1]).toMatchObject({ evaluation: 'e2', answers: [{ package: 'ring@0.17.9', value: 'ISC' }] });
    });

    it('a package without a tick stays without a tick', async () => {
      const { page, fixture, api, frames } = await typeAnswer([{ ...ring, same_license_file: ['hyper@1.6.0', 'zlib@1.3'] }]);
      const boxes = () => [...page.querySelectorAll<HTMLInputElement>('app-package-question-step gr-checkbox input')];
      boxes()[0].click();
      await settle(fixture);
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e2', state: { type: 'reading', done: 0, total: 9 } })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      api.getReleaseSbom.mockReturnValue(newerPage([{ ...newerRing, same_license_file: ['hyper@1.7.0', 'zlib@1.3'] }], [...newerRows, buildPackageRow('hyper@1.7.0')]));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      expect(boxes().slice(0, 2).map(({ checked }) => checked)).toEqual([false, true]);
      await press(fixture, page, 'Save');
      expect(api.saveAnswers.mock.calls[0][1].answers.map(({ package: id }) => id)).toEqual(['ring@0.17.9', 'zlib@1.3']);
    });

    it('an answer for several packages moves too', async () => {
      const { page, fixture, api } = await show();
      for (const label of ['ring 0.17.8', 'zlib 1.3']) check(page, `Select ${label}`)!.click();
      await settle(fixture);
      await press(fixture, page, 'Answer selected, 2 questions');
      await choose(fixture, 'license');
      await typeLicense(fixture, 'ISC');
      api.saveAnswers.mockReturnValueOnce(refusal());
      api.getReleaseSbom.mockReturnValue(newerPage([newerRing, hyper, zlib]));
      await press(fixture, page, 'Save and next');
      expect(heading(page)).toBe('License of 2 packages');
      expect(typedLicense(page)).toBe('ISC');
      await press(fixture, page, 'Save and next');
      expect(api.saveAnswers.mock.calls[1][1].answers.map(({ package: id }) => id)).toEqual(['ring@0.17.9', 'zlib@1.3']);
    });

    it.each<[string, OpenQuestion[], string]>([
      ['no version', [hyper], 'License of ring'],
      ['two versions', [newerRing, { ...ring, package: 'ring@0.18.0' }, hyper], 'License of ring 0.17.8'],
    ])('%s of the package in the newer build keeps the answer on the screen', async (_name, questions, shownHeading) => {
      const { page, fixture, api } = await typeAnswer();
      api.saveAnswers.mockReturnValueOnce(refusal());
      api.getReleaseSbom.mockReturnValue(newerPage(questions, questions.map(({ package: id }) => buildPackageRow(id))));
      await press(fixture, page, 'Save and next');
      expect(heading(page)).toBe(shownHeading);
      expect(typedLicense(page)).toBe('ISC');
      expect(clean(page)).toContain('This package is not in the newest build. Copy your answer to another question.');
      expect(clean(page)).not.toContain('save again');
      expect(clean(page)).not.toContain('Another person answered');
      expect(fixture.componentInstance.canDeactivate()).not.toBe(true);
    });
  });

  describe('a newer build without a safe question for the typed answer', () => {
    const changedQuestionText = 'Another person or a newer build changed this question. Check your answer and save again.';
    const packageGoneText = 'This package is not in the newest build. Copy your answer to another question.';
    const license = (id: string) => buildOpenQuestion({ package: id });
    const packagesOf = (...ids: string[]) => ids.map((id) => buildPackageRow(id, { name: id.replace(/^\w+:|@.*/g, '') }));
    const build = (questions: OpenQuestion[], ...packages: string[]) => ({ questions, packages: packagesOf(...packages) });
    type Build = ReturnType<typeof build>;

    async function typeAndLoadNewerBuild(older: Build, newer: Build, typed: [number, string][], openedLast?: number) {
      const context = await show({ getReleaseSbom: () => of(buildSbomPage(older)) });
      const { fixture, api, frames } = context;
      for (const [index, text] of typed) {
        await openRow(fixture, index);
        await choose(fixture, 'license');
        await typeLicense(fixture, text);
      }
      if (openedLast !== undefined) await openRow(fixture, openedLast);
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e2', change_key: 'k5', ...newer })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      return { ...context, sentPackages: () => api.saveAnswers.mock.calls.map(([, { answers }]) => answers.map(({ package: id }) => id)) };
    }

    it('the answer never moves to a package of another ecosystem', async () => {
      const { page, fixture, api, sentPackages } = await typeAndLoadNewerBuild(
        build([license('nix:gateway@2.4.0'), license('cargo:gateway@2.4.0')], 'nix:gateway@2.4.0', 'cargo:gateway@2.4.0'),
        build([license('cargo:gateway@2.4.1')], 'nix:gateway@2.4.1', 'cargo:gateway@2.4.1'),
        [[0, 'ISC']],
      );
      const expectAnswerToCopy = () => {
        expect(heading(page)).toBe('License of gateway 2.4.0');
        expect(typedLicense(page)).toBe('ISC');
        expect(clean(page)).toContain(packageGoneText);
        expect(clean(page)).not.toContain(changedQuestionText);
      };
      expectAnswerToCopy();
      api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('This package is not in the release', 400)));
      await press(fixture, page, 'Save and next');
      expect(sentPackages()).toEqual([['nix:gateway@2.4.0']]);
      expectAnswerToCopy();
    });

    it.each([['before a save', false], ['after a refused save', true]])('the text about a missing package goes away when the package is back, %s', async (_name, isSaved) => {
      const older = build([license('cargo:ring@1.0.0'), license('cargo:hyper@1.0.0')], 'cargo:ring@1.0.0', 'cargo:hyper@1.0.0');
      const { page, fixture, api, frames } = await typeAndLoadNewerBuild(older, build([license('cargo:hyper@1.0.0')], 'cargo:hyper@1.0.0'), [[0, 'ISC']]);
      expect(clean(page)).toContain(packageGoneText);
      if (isSaved) {
        api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('This package is not in the release', 400)));
        await press(fixture, page, 'Save and next');
        expect(clean(page)).toContain(packageGoneText);
      }
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e3', change_key: 'k6', ...older })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      expect(heading(page)).toBe('License of ring');
      expect(typedLicense(page)).toBe('ISC');
      expect(clean(page)).not.toContain(packageGoneText);
      expect(clean(page).includes(changedQuestionText)).toBe(isSaved);
    });

    it('the answer never moves to another version when its own is still in the build', async () => {
      const { page, fixture, sentPackages } = await typeAndLoadNewerBuild(
        build([license('cargo:ring@0.16.20'), license('cargo:ring@0.17.8')], 'cargo:ring@0.16.20', 'cargo:ring@0.17.8'),
        build([license('cargo:ring@0.17.9')], 'cargo:ring@0.16.20', 'cargo:ring@0.17.9'),
        [[0, 'ISC']],
      );
      expect(typedLicense(page)).toBe('ISC');
      expect(clean(page)).toContain(changedQuestionText);
      await press(fixture, page, 'Save and next');
      expect(sentPackages()).toEqual([['cargo:ring@0.16.20']]);
    });

    it('an answer for several packages names that all of them are gone', async () => {
      const older = build([license('cargo:ring@1.0.0'), license('cargo:zlib@1.0.0'), license('cargo:hyper@1.0.0')], 'cargo:ring@1.0.0', 'cargo:zlib@1.0.0', 'cargo:hyper@1.0.0');
      const { page, fixture, api, frames, notify } = await show({ getReleaseSbom: () => of(buildSbomPage(older)) });
      for (const name of ['ring', 'zlib']) check(page, `Select ${name} 1.0.0`)!.click();
      await settle(fixture);
      await press(fixture, page, 'Answer selected, 2 questions');
      await choose(fixture, 'license');
      await typeLicense(fixture, 'ISC');
      await openRow(fixture, 0);
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e2', ...build([license('cargo:hyper@1.0.0')], 'cargo:hyper@1.0.0') })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      expect(notify.notice).toHaveBeenCalledExactlyOnceWith('2 packages: These packages are not in the newest build. Copy your answer to another question.');
    });

    it('the answers of two versions stay when the newer build has only one other version', async () => {
      const { page, notify } = await typeAndLoadNewerBuild(
        build([license('cargo:ring@0.16.20'), license('cargo:ring@0.17.8')], 'cargo:ring@0.16.20', 'cargo:ring@0.17.8'),
        build([license('cargo:ring@0.18.0')], 'cargo:ring@0.18.0'),
        [[1, 'MIT'], [0, 'ISC']],
      );
      expect(heading(page)).toBe('License of ring');
      expect(typedLicense(page)).toBe('ISC');
      expect(clean(page)).toContain(packageGoneText);
      expect(notify.notice).toHaveBeenCalledExactlyOnceWith(`ring 0.17.8: ${packageGoneText}`);
    });

    it.each<[string, Build, Partial<ReleaseSbomResponse>]>([
      ['its package is gone', build([license('cargo:hyper@1.0.0')], 'cargo:hyper@1.0.0'), {}],
      ['only its question is gone', build([license('cargo:hyper@1.0.0')], 'cargo:ring@1.0.0', 'cargo:hyper@1.0.0'), {}],
      ['the newer build is being read', build([]), { state: { type: 'reading', done: 0, total: 9 } }],
    ])('asks before the page is left with a typed answer that the list cannot open: %s', async (_name, newer, state) => {
      const older = build([license('cargo:hyper@1.0.0'), license('cargo:ring@1.0.0')], 'cargo:hyper@1.0.0', 'cargo:ring@1.0.0');
      const { page, fixture, confirm } = await typeAndLoadNewerBuild(older, { ...newer, ...state }, [[1, 'ISC']], 0);
      expect(typedLicense(page)).toBeUndefined();
      fixture.componentInstance.canDeactivate();
      expect(confirm).toHaveBeenCalledTimes(1);
    });

    it('an answer for several packages is not saved for a package without a tick', async () => {
      const older = build([license('nix:gateway@2.4.0'), license('nix:zlib@1.3')], 'nix:gateway@2.4.0', 'nix:zlib@1.3');
      const { page, fixture, api, frames } = await show({ getReleaseSbom: () => of(buildSbomPage(older)) });
      for (const box of page.querySelectorAll<HTMLInputElement>('app-open-question-list li input[type=checkbox]')) box.click();
      await settle(fixture);
      await press(fixture, page, 'Answer selected, 2 questions');
      await choose(fixture, 'license');
      await typeLicense(fixture, 'ISC');
      const newer = build([license('cargo:gateway@2.4.1'), license('nix:zlib@1.3')], 'nix:gateway@2.4.1', 'cargo:gateway@2.4.1', 'nix:zlib@1.3');
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e2', change_key: 'k5', ...newer })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      expect(clean(page)).toContain(changedQuestionText);
      await press(fixture, page, 'Save and next');
      expect(api.saveAnswers.mock.calls[0][1].answers.map(({ package: id }) => id)).toEqual(['nix:zlib@1.3']);
    });

    async function selectTwoOfThreeAndLoadNewerBuild() {
      const older = build(['ring', 'hyper', 'zlib'].map((name) => license(`cargo:${name}@1.0.0`)), 'cargo:ring@1.0.0', 'cargo:hyper@1.0.0', 'cargo:zlib@1.0.0');
      const context = await show({ getReleaseSbom: () => of(buildSbomPage(older)) });
      const { page, fixture, api, frames } = context;
      const openFor = async (...names: string[]) => {
        for (const box of page.querySelectorAll<HTMLInputElement>('app-open-question-list li input[type=checkbox]')) {
          if (box.checked !== names.some((name) => box.getAttribute('aria-label') === `Select ${name} 1.0.0`)) box.click();
        }
        await settle(fixture);
        await press(fixture, page, 'Answer selected, 2 questions');
      };
      const answerFor = async (text: string, ...names: string[]) => {
        await openFor(...names);
        await choose(fixture, 'license');
        await typeLicense(fixture, text);
      };
      const loadBuild = async (evaluation: string, content: Build) => {
        api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation, change_key: evaluation, ...content })));
        frames.next(releaseEvent);
        await settle(fixture, 350);
      };
      return { ...context, older, openFor, answerFor, loadBuild };
    }

    it('the answers for two selections stay apart when one package of both is left', async () => {
      const { page, older, openFor, answerFor, loadBuild } = await selectTwoOfThreeAndLoadNewerBuild();
      await answerFor('MIT', 'ring', 'hyper');
      await answerFor('ISC', 'ring', 'zlib');
      await openFor('ring', 'hyper');
      await loadBuild('e2', build([license('cargo:ring@1.0.0')], 'cargo:ring@1.0.0'));
      expect(typedLicense(page)).toBe('MIT');
      await loadBuild('e3', older);
      expect(typedLicense(page)).toBe('MIT');
      await openFor('ring', 'zlib');
      expect(typedLicense(page)).toBe('ISC');
    });

    it('a selection without an answer shows the typed answer of the package that is left', async () => {
      const { page, fixture, api, notify, openFor, answerFor, loadBuild } = await selectTwoOfThreeAndLoadNewerBuild();
      await answerFor('ISC', 'ring', 'zlib');
      await openFor('ring', 'hyper');
      expect(typedLicense(page)).toBeUndefined();
      await loadBuild('e2', build([license('cargo:ring@1.0.0')], 'cargo:ring@1.0.0'));
      expect(typedLicense(page)).toBe('ISC');
      expect(clean(page)).toContain(changedQuestionText);
      expect(notify.notice).not.toHaveBeenCalled();
      await press(fixture, page, 'Save');
      expect(api.saveAnswers.mock.calls[0][1].answers).toMatchObject([{ package: 'cargo:ring@1.0.0', value: 'ISC' }]);
    });

    it('a refused save of an answer that kept its selection shows the reason next to it', async () => {
      const older = build([license('cargo:ring@1.0.0'), license('cargo:zlib@1.0.0')], 'cargo:ring@1.0.0', 'cargo:zlib@1.0.0');
      const { page, fixture, api, frames, notify } = await show({ getReleaseSbom: () => of(buildSbomPage(older)) });
      for (const box of page.querySelectorAll<HTMLInputElement>('app-open-question-list li input[type=checkbox]')) box.click();
      await settle(fixture);
      await press(fixture, page, 'Answer selected, 2 questions');
      await choose(fixture, 'license');
      await typeLicense(fixture, 'ISC');
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ ...older, questions: older.questions.slice(0, 1) })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      api.saveAnswers.mockReturnValueOnce(throwError(() => new ApiError('Database is down', 500)));
      await press(fixture, page, 'Save');
      expect(clean(page)).toContain('Database is down');
      expect(typedLicense(page)).toBe('ISC');
      expect(notify.failure).not.toHaveBeenCalled();
    });

    it('a package that is new next to the same license file gets no tick', async () => {
      const { page, fixture, sentPackages } = await typeAndLoadNewerBuild(
        build([{ ...license('cargo:ring@0.17.8'), same_license_file: ['cargo:zlib@1.3'] }], 'cargo:ring@0.17.8', 'cargo:zlib@1.3'),
        build([{ ...license('cargo:ring@0.17.9'), same_license_file: ['cargo:hyper@1.4.0', 'cargo:zlib@1.3'] }], 'cargo:ring@0.17.9', 'cargo:hyper@1.4.0', 'cargo:zlib@1.3'),
        [[0, 'ISC']],
      );
      await press(fixture, page, 'Save');
      expect(sentPackages()).toEqual([['cargo:ring@0.17.9', 'cargo:zlib@1.3']]);
    });
  });

  describe('after the page is left', () => {
    const error = new ApiError('Database is down', 500);

    async function setUpSaveWithOpenReply() {
      const context = await show();
      const reply = new Subject<SaveAnswersResponse>();
      context.api.saveAnswers.mockReturnValueOnce(reply);
      return { ...context, reply };
    }

    it('a failed save is named', async () => {
      const { page, fixture, notify, reply } = await setUpSaveWithOpenReply();
      await press(fixture, page, 'Save and next');
      fixture.destroy();
      reply.error(error);
      expect(notify.failure).toHaveBeenCalledExactlyOnceWith('Failed to save the answer for ring', error);
    });

    it('a refused save is named, answers typed on the page get no message', async () => {
      const { page, fixture, api, notify, reply } = await setUpSaveWithOpenReply();
      await openRow(fixture, 1);
      await choose(fixture, 'license');
      await typeLicense(fixture, 'ISC');
      await openRow(fixture, 0);
      await press(fixture, page, 'Save and next');
      fixture.destroy();
      const refusal = new ApiError('Load the page again', 409, 'release_changed_meanwhile');
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e2', change_key: 'k5', questions: [zlib], packages: [buildPackageRow('zlib@1.3')] })));
      reply.error(refusal);
      await wait();
      expect(notify.failure).toHaveBeenCalledExactlyOnceWith('Failed to save the answer for ring', refusal);
      expect(notify.notice).not.toHaveBeenCalled();
    });

    it('failed suggestions are named', async () => {
      const { page, fixture, notify, reply } = await setUpSaveWithOpenReply();
      await press(fixture, page, 'Accept 2 suggestions');
      await press(fixture, dialog()!, 'Accept 2');
      fixture.destroy();
      reply.error(error);
      expect(notify.failure).toHaveBeenCalledExactlyOnceWith('Failed to save the answers', error);
    });

    it.each([
      ['an answer', 'MIT', (fixture: ComponentFixture<unknown>, page: HTMLElement) => press(fixture, page, 'Save and next')],
      ['suggestions', '2 licenses', async (fixture: ComponentFixture<unknown>, page: HTMLElement) => {
        await press(fixture, page, 'Accept 2 suggestions');
        await press(fixture, dialog()!, 'Accept 2');
      }],
    ] as const)('saves %s with the toast only, Undo confirms itself', async (_name, savedText, save) => {
      const { page, fixture, api, notify, reply } = await setUpSaveWithOpenReply();
      await save(fixture, page);
      fixture.destroy();
      reply.next(savedPage([zlib]));
      await wait();
      expect(notify.successWithUndo).toHaveBeenCalledExactlyOnceWith(`Saved: ${savedText}`, expect.any(Function));
      expect(notify.notice).not.toHaveBeenCalled();
      notify.successWithUndo.mock.calls[0][1]();
      await wait();
      expect(api.undoAnswers).toHaveBeenCalledExactlyOnceWith('r1', 'g1', { evaluation: 'e1', change_key: 'k2' });
      expect(notify.success).toHaveBeenCalledExactlyOnceWith('Undone');
    });

    it('Undo waits for a running save and sends its key', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      const reply = new Subject<SaveAnswersResponse>();
      api.saveAnswers.mockReturnValueOnce(reply);
      await press(fixture, page, 'Save and next');
      fixture.destroy();
      notify.successWithUndo.mock.calls[0][1]();
      await wait();
      expect(api.undoAnswers).not.toHaveBeenCalled();
      reply.next(savedPage([zlib], [], 'g2', 'k3'));
      await wait();
      expect(api.undoAnswers).toHaveBeenCalledExactlyOnceWith('r1', 'g1', { evaluation: 'e1', change_key: 'k3' });
      expect(notify.success).toHaveBeenCalledExactlyOnceWith('Undone');
    });

    it('a refused Undo works with the next click', async () => {
      const { page, fixture, api, notify } = await show();
      await press(fixture, page, 'Save and next');
      fixture.destroy();
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ evaluation: 'e2', change_key: 'k5', packages: rows })));
      api.undoAnswers.mockReturnValueOnce(throwError(() => new ApiError('Load the page again', 409, 'release_changed_meanwhile')));
      notify.successWithUndo.mock.calls[0][1]();
      await wait();
      expect(notify.success).not.toHaveBeenCalled();
      notify.noticeWithUndo.mock.calls[0][1]();
      await wait();
      expect(api.undoAnswers).toHaveBeenLastCalledWith('r1', 'g1', { evaluation: 'e2', change_key: 'k5' });
      expect(notify.success).toHaveBeenCalledExactlyOnceWith('Undone');
    });

    it('the look-up of public packages ends', async () => {
      const packages = Array.from({ length: 1001 }, (_, index) => buildPackageRow(`package-${index}@1`));
      const questions = packages.map(({ id }) => buildOpenQuestion({ package: id }));
      const { page, fixture, api } = setup({ getReleaseSbom: () => of(buildSbomPage({ questions, packages })) });
      await settle(fixture);
      const answer = new Subject<LicenseLookupAnswer[]>();
      api.lookUpLicenses.mockReturnValue(answer);
      await press(fixture, page, 'Look up public packages');
      fixture.destroy();
      expect(answer.observed).toBe(false);
      expect(api.lookUpLicenses).toHaveBeenCalledTimes(1);
    });
  });

  it('a failed first load does not replace the page of a later load', async () => {
    const first = new Subject<ReleaseSbomResponse>();
    const { page, fixture, api, frames } = await show({ getReleaseSbom: () => first });
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [ring], packages: rows })));
    frames.next(releaseEvent);
    await settle(fixture, 350);
    expect(heading(page)).toBe('License of ring');
    first.error(new ApiError('Database is down', 500));
    await settle(fixture);
    expect(heading(page)).toBe('License of ring');
    expect(clean(page)).not.toContain('Database is down');
  });

  it('names a closed live connection', async () => {
    const { page, fixture, frames } = await show();
    frames.complete();
    await settle(fixture);
    expect(page.querySelector('gr-updates-stopped-warning')).not.toBeNull();
  });

  it('Add a missing file links to the project settings and is hidden without editProducts', async () => {
    const { page } = await show();
    expect(find<HTMLAnchorElement>(page, 'Add a missing file')!.getAttribute('href')).toBe('/project/acme/sbom');
    TestBed.resetTestingModule();
    const other = await show({ permissions: [] });
    expect(find(other.page, 'Add a missing file')).toBeUndefined();
  });

  it('viewer sees questions without inputs', async () => {
    const { page, api } = await show({ permissions: [] });
    expect(rowNames(page)).toHaveLength(3);
    expect(page.querySelector('input, textarea, select')).toBeNull();
    expect(find(page, 'Accept 2 suggestions')).toBeUndefined();
    expect(find(page, 'Look up public packages')).toBeUndefined();
    expect(api.getManufacturer).not.toHaveBeenCalled();
  });

  it('shows a failed load with a way to try again', async () => {
    const { page, fixture } = await show({ getReleaseSbom: () => throwError(() => new ApiError('Database is down', 500)) });
    expect(clean(page)).toContain('Database is down');
    expect(fixture.componentInstance.draft()).toBeNull();
  });

  it('below 768 px list and question are two steps with a back button in the page header', async () => {
    const { page, fixture } = await show();
    const layout = page.querySelector('gr-list-detail-layout')!;
    expect(layout.classList).not.toContain('shows-opened-entry');
    expect(page.querySelector('.page-layout__phone-back')).toBeNull();
    page.querySelectorAll<HTMLButtonElement>('app-open-question-list li button')[1].click();
    await settle(fixture);
    expect(layout.classList).toContain('shows-opened-entry');
    await press(fixture, page.querySelector('.page-layout__header')!, 'All questions');
    expect(layout.classList).not.toContain('shows-opened-entry');
    expect(page.querySelector('.page-layout__phone-back')).toBeNull();
    expect(clean(document.activeElement)).toContain('hyper');
  });

  describe('long groups on phones', () => {
    const questions = Array.from({ length: 12 }, (_, index) => buildOpenQuestion({ package: `package-${index + 1}@1` }));

    it('show their first rows, Show all adds the others and focuses the first of them', async () => {
      mockPhoneWidth();
      const { page, fixture } = await show({ questions });
      expect(rowNames(page)).toEqual(['package-1', 'package-2', 'package-3', 'package-4']);
      await press(fixture, page, 'Show all 12 of Missing license');
      expect(rowNames(page)).toHaveLength(12);
      expect(clean(document.activeElement)).toContain('package-5');
      expect(find(page, 'Show all 12 of Missing license')).toBeUndefined();
    });

    it('show all rows when the question left with All questions is one of the others', async () => {
      mockPhoneWidth();
      const { page, fixture } = await show({ questions });
      await openRow(fixture, 3);
      await press(fixture, page, 'Skip');
      await press(fixture, page, 'All questions');
      expect(clean(document.activeElement)).toContain('package-5');
    });
  });

  it('a release without packages yet says that they are loading', async () => {
    const state: ReleaseState = { type: 'reading', done: 0, total: 0 };
    const { page } = await show({ questions: [], state, getReleaseSbom: () => of(buildSbomPage({ state })) });
    expect(clean(page.querySelector('gr-empty-state'))).toContain('Loading packages');
  });

  describe('groups', () => {
    const groupButton = (page: ParentNode, name: string) => [...page.querySelectorAll<HTMLButtonElement>('app-open-question-list h2 button')].find((button) => clean(button).includes(name))!;
    const file = buildOpenQuestion({ package: 'hyper@1.4.0', kind: { type: 'missing_creator' }, field: 'creator' });

    it('collapse with their heading, which keeps the number of questions', async () => {
      const { page, fixture } = await show({ questions: [ring, zlib, file] });
      groupButton(page, 'Missing license').click();
      await settle(fixture);
      expect(groupButton(page, 'Missing license').getAttribute('aria-expanded')).toBe('false');
      expect(clean(groupButton(page, 'Missing license'))).toContain('2');
      expect(rowNames(page)).toEqual(['hyper']);
      groupButton(page, 'Missing license').click();
      await settle(fixture);
      expect(rowNames(page)).toEqual(['ring', 'zlib', 'hyper']);
    });

    it('collapse and expand together', async () => {
      const { page, fixture } = await show({ questions: [ring, zlib, file] });
      await press(fixture, page, 'Collapse all');
      expect(rowNames(page)).toEqual([]);
      await press(fixture, page, 'Expand all');
      expect(rowNames(page)).toHaveLength(3);
    });

    it('open when the next question is in a collapsed one', async () => {
      const { page, fixture } = await show({ questions: [ring, file] });
      groupButton(page, 'Missing creator').click();
      await settle(fixture);
      await press(fixture, page, 'Skip');
      expect(heading(page)).toBe('Creator of hyper');
      expect(groupButton(page, 'Missing creator').getAttribute('aria-expanded')).toBe('true');
    });

    it('stay collapsed after a visit to All packages', async () => {
      const { page, fixture } = await show({ questions: [ring, file] });
      await press(fixture, page, 'Collapse all');
      await press(fixture, page, 'All packages');
      await press(fixture, page, 'To fix');
      expect(rowNames(page)).toEqual([]);
    });

    it('mark the heading while the opened question is collapsed', async () => {
      const { page, fixture } = await show({ questions: [ring, file] });
      const marks = () => ['Missing license', 'Missing creator'].map((name) => groupButton(page, name).getAttribute('aria-current'));
      expect(marks()).toEqual([null, null]);
      await press(fixture, page, 'Collapse all');
      expect(marks()).toEqual(['true', null]);
    });
  });

  it('rows of a long list grow with the font size of the browser', async () => {
    document.documentElement.style.fontSize = '24px';
    onTestFinished(() => void document.documentElement.style.removeProperty('font-size'));
    const { page } = await show({ questions: Array.from({ length: 5000 }, (_, index) => buildOpenQuestion({ package: `package-${index}@1` })) });
    const list = page.querySelector<HTMLElement>('app-open-question-list ul')!;
    expect(parseFloat(list.style.paddingBottom)).toBe((5000 - rowNames(page).length) * rowHeight * 1.5);
  });

  it('a license keeps its color and its filter when it becomes one of the smaller ones', async () => {
    const licensed = ['MIT', 'ISC', 'Zlib', 'curl', '0BSD'].map((license) => buildPackageRow(`${license}@1`, { license }));
    const count = (packages: number[]) => licensed.map(({ license }, index) => ({ expression: license!, packages: packages[index] }));
    const { page, fixture, api, frames } = await show({
      getReleaseSbom: () => of(buildSbomPage({ questions: [ring], packages: licensed, licenses: count([9, 8, 7, 6, 1]) })),
    });
    await press(fixture, page, 'All packages');
    await press(fixture, page, 'curl 6');
    const color = () => find(page, 'curl 6')!.querySelector('i')!.getAttribute('style');
    expect(find(page, 'All 31')!.getAttribute('aria-selected')).toBe('false');
    const before = color();
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [ring], packages: licensed, licenses: count([9, 8, 7, 6, 20]) })));
    api.getRelease.mockReturnValue(of(buildReleaseSummary({ id: 'r1', version: '2.4.0', state: { type: 'ready', open_questions: 1, open_questions_can_change: false, all_packages_known: true }, evaluation: 'e2' })));
    frames.next(releaseEvent);
    await settle(fixture, 1400);
    expect(find(page, 'Other 20')).toBeDefined();
    expect(color()).toBe(before);
    expect(find(page, 'curl 6')!.getAttribute('aria-selected')).toBe('true');
  });

  it('focus moves to the question heading', async () => {
    const { page, fixture } = await show();
    expect(document.activeElement?.tagName).not.toBe('H2');
    await press(fixture, page, 'Save and next');
    expect(clean(document.activeElement)).toBe('License of hyper');
    await press(fixture, page, 'Skip');
    expect(clean(document.activeElement)).toBe('License of zlib');
  });

  it('works with the keyboard only', async () => {
    const { page, fixture } = await show();
    const buttons = () => [...page.querySelectorAll<HTMLButtonElement>('app-open-question-list li button')];
    expect(buttons().map((button) => button.tabIndex)).toEqual([0, -1, -1]);
    buttons()[0].focus();
    buttons()[0].dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
    await settle(fixture);
    expect(document.activeElement).toBe(buttons()[1]);
    expect(buttons().map((button) => button.tabIndex)).toEqual([-1, 0, -1]);
    buttons()[1].click();
    await settle(fixture);
    expect(clean(document.activeElement)).toBe('License of hyper');
  });

  it('renders only the visible part of a long list', async () => {
    const questions = Array.from({ length: 5000 }, (_, index) => buildOpenQuestion({ package: `package-${index}@1` }));
    const { page } = await show({ questions });
    expect(clean(page.querySelector('app-open-question-list'))).toContain('5000');
    expect(rowNames(page).length).toBeLessThan(100);
  });

  describe('a row of a long list outside the visible part', () => {
    const questions = Array.from({ length: 5000 }, (_, index) => buildOpenQuestion({ package: `package-${index}@1` }));
    const scrollTo = async (fixture: ComponentFixture<unknown>, page: ParentNode, top: number, height = 600) => {
      const area = (element: Element, y: number) => vi.spyOn(element, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, y, 300, height));
      area(page.querySelector('app-open-question-list')!, 0);
      area(page.querySelector('app-open-question-list ul')!, -top);
      window.dispatchEvent(new Event('scroll'));
      await settle(fixture);
    };

    it('keeps the focus, arrow keys go on from it', async () => {
      const { page, fixture } = await show({ questions });
      page.querySelector<HTMLButtonElement>('app-open-question-list li button')!.focus();
      await scrollTo(fixture, page, 100 * rowHeight);
      expect(rowNames(page)).toContain('package-105');
      expect(rowNames(page)).not.toContain('package-1');
      expect(clean(document.activeElement)).toContain('package-0');
      document.activeElement!.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
      await settle(fixture);
      expect(clean(document.activeElement?.querySelector('.name'))).toBe('package-1');
    });

    it('keeps the place of the other rows', async () => {
      const { page, fixture } = await show({ questions });
      page.querySelectorAll<HTMLButtonElement>('app-open-question-list li button')[2].focus();
      await scrollTo(fixture, page, 100 * rowHeight);
      const list = page.querySelector<HTMLElement>('app-open-question-list ul')!;
      const shown = [...list.querySelectorAll<HTMLElement>('li')];
      const gaps = shown.reduce((sum, row) => sum + parseFloat(row.style.marginTop || '0'), 0);
      expect(parseFloat(list.style.paddingTop)).toBe(2 * rowHeight);
      expect(parseFloat(list.style.paddingTop) + gaps + shown.length * rowHeight + parseFloat(list.style.paddingBottom)).toBe(5000 * rowHeight);
    });

    it('All questions goes back to it', async () => {
      const { page, fixture } = await show({ questions });
      await scrollTo(fixture, page, 3000 * rowHeight);
      [...page.querySelectorAll<HTMLButtonElement>('app-open-question-list li button')].find((button) => clean(button).startsWith('package-3005'))!.click();
      await settle(fixture);
      await scrollTo(fixture, page, 0, 0);
      await press(fixture, page, 'All questions');
      expect(clean(document.activeElement?.querySelector('.name'))).toBe('package-3005');
      await scrollTo(fixture, page, 3000 * rowHeight);
      expect(rowNames(page)).toContain('package-3004');
      expect(clean(document.activeElement?.querySelector('.name'))).toBe('package-3005');
    });
  });

  describe('each state of spec §2.6 shows its text and action', () => {
    it.each([...releaseStateCases, ['ready', { release: {}, text: 'Package URL', actions: [] }] as (typeof releaseStateCases)[number]])('%s', async (_name, { release, product, text, actions }) => {
      const { page } = await show({ questions: [], state: release.state, release, product });
      expect(clean(page)).toContain(text);
      for (const action of actions) expect(find(page, action), action).toBeDefined();
      expect(page.querySelector('app-open-question-list')).toBeNull();
    });
  });

  it('No trigger builds main fills branches and tags, polling without Git host events', async () => {
    const answers: Answers = { questions: [], release: { version: null }, state: { type: 'no_finished_build' } };
    const product = { builds_next_release_branch: false, next_release_branch: 'main' };
    const events = await show({ ...answers, product: { ...product, receives_git_host_events: true } });
    expect(decodeURIComponent(find<HTMLAnchorElement>(events.page, 'Add trigger')!.getAttribute('href')!)).toMatch(/reporter_push.*main.*!\*/);
    TestBed.resetTestingModule();
    const polling = await show({ ...answers, product: { ...product, receives_git_host_events: false } });
    expect(find<HTMLAnchorElement>(polling.page, 'Add trigger')!.getAttribute('href')).toContain('polling');
  });

  it('asks before the page is left with an answer that is not saved', async () => {
    const { fixture, confirm } = await show();
    expect(fixture.componentInstance.canDeactivate()).toBe(true);
    await choose(fixture, 'own_license');
    await type(fixture, '#own-license-text', 'Long text');
    fixture.componentInstance.canDeactivate();
    expect(confirm).toHaveBeenCalledTimes(1);
  });

  it('does not ask for an answer to a question that someone else closed', async () => {
    const { page, fixture, api, frames } = await show();
    await choose(fixture, 'own_license');
    await type(fixture, '#own-license-text', 'Long text');
    const reload = async (questions: OpenQuestion[]) => {
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions, packages: rows })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
    };
    await reload([hyper, zlib]);
    expect(heading(page)).toBe('License of ring');
    expect(fixture.componentInstance.canDeactivate()).not.toBe(true);
    await openRow(fixture, 0);
    expect(fixture.componentInstance.canDeactivate()).toBe(true);
  });

  it('opens the releases after the release was deleted', async () => {
    const { fixture } = await show();
    const navigate = vi.spyOn(TestBed.inject(Router), 'navigateByUrl').mockResolvedValue(true);
    fixture.componentInstance.leaveDeletedRelease();
    expect(decodeURIComponent(String(navigate.mock.calls[0][0]))).toBe('/project/acme/task/gateway/releases');
  });

  const published = { document_version: 1, published_at: '2026-12-12T10:00:00', open_questions: 0 };
  const tab = (page: ParentNode, label: string) => [...page.querySelectorAll<HTMLElement>('gr-tab-switch button')].find((button) => clean(button) === label);

  it('the header has Download, Publish and a menu with Changes', async () => {
    const { page, fixture } = await show();
    expect(findByText(page, 'Download')).toBeDefined();
    expect(findByText(page, 'Publish')).toBeDefined();
    await press(fixture, page, 'Actions for gateway 2.4.0');
    expect(findByText(document, 'Changes (1)')).toBeDefined();
  });

  it('a user without editProducts sees changes, files and published versions, but no Publish', async () => {
    const { page, fixture } = await show({ permissions: [], release: { published } });
    await press(fixture, page, 'Actions for gateway 2.4.0');
    expect([...document.querySelectorAll('[role=menuitem]')].map(releaseSbomPageTestActions.clean)).toEqual(['Product settings', 'Changes (1)']);
    expect(findByText(page, 'Download')).toBeDefined();
    expect([...page.querySelectorAll('button')].some((button) => clean(button).startsWith('Publish '))).toBe(false);
    expect(page.querySelector('app-release-sbom-publish-dialog')).toBeNull();
    tab(page, 'Published versions')!.click();
    await settle(fixture);
    expect(clean(page.querySelector('app-published-versions'))).toContain('SBOM 1');
  });

  it('opens the published versions after publishing', async () => {
    const { page, fixture, api, notify } = await show({ questions: [] });
    api.getManufacturer.mockReturnValue(of({ name: 'Acme GmbH', contact: 'https://acme.example', managed: false }));
    await press(fixture, page, 'Publish');
    await press(fixture, dialog()!, 'Publish');
    expect(api.publishReleaseSbom).toHaveBeenCalledTimes(1);
    expect(notify.success).toHaveBeenCalledExactlyOnceWith('SBOM 1 published');
    expect(clean(page.querySelector('app-published-versions'))).toContain('SBOM 1');
    expect(clean(page.querySelector('app-release-sbom-publish-dialog'))).toContain('Published');
  });

  it('counts the new questions after a complete SBOM and explains them behind the icon', async () => {
    const { page } = await show({ release: { published } });
    const line = page.querySelector('.new-questions');
    expect(clean(line)).toContain('3 new questions since SBOM 1');
    const help = line!.querySelector('a[aria-label="New questions"]')!;
    expect(document.getElementById(help.getAttribute('aria-describedby')!)?.textContent).toContain('SBOM 1 stays published');
  });

  it('names another build of the release as a cause of new questions', async () => {
    const { page } = await show({ release: { published } });
    const help = page.querySelector('.new-questions a[aria-label="New questions"]')!;
    expect(document.getElementById(help.getAttribute('aria-describedby')!)?.textContent).toContain('another build');
  });

  it('has no line about new questions while files are being read again', async () => {
    const { page } = await show({ release: { published }, getReleaseSbom: () => of(buildSbomPage({ questions: [ring], packages: rows, packages_being_read: true })) });
    expect(clean(page)).toContain('1 to fix');
    expect(page.querySelector('.new-questions')).toBeNull();
  });

  it('has no line about new questions before the first SBOM and after publishing with open questions', async () => {
    const { page, fixture } = await show();
    expect(page.querySelector('.new-questions')).toBeNull();
    fixture.componentInstance['onPublishFinished'](buildPublishedSbomVersion({ complete: false, open_questions: 3, reason: 'Later' }));
    fixture.detectChanges();
    expect(page.querySelector('.new-questions')).toBeNull();
  });

  it('Read again starts reading and shows the published files without tabs', async () => {
    const { page, fixture, api } = await show({ questions: [], release: { published } });
    api.collectRelease.mockReturnValueOnce(of(buildReleaseSummary({ id: 'r1', published, state: { type: 'reading', done: 0, total: 3 } })));
    await clickReleaseMenuEntry(fixture, page, 'Read again');
    expect(api.collectRelease).toHaveBeenCalledTimes(1);
    expect(clean(page.querySelector('gr-status-badge'))).toBe('Reading');
    expect(page.querySelector('[role=tab]')).toBeNull();
    expect(findByText(page, 'Download CycloneDX, SBOM 1')).toBeDefined();
  });

  it('the next release has Create release and no published versions', async () => {
    const { page } = await show({ release: { version: null } });
    expect(findByText(page, 'Create release')).toBeDefined();
    expect([...page.querySelectorAll('[role=tab]')].map(clean)).toEqual(['To fix', 'All packages']);
  });

  it('a hidden release shows its reason', async () => {
    const { page } = await show({ release: { published, unlisted_reason: 'Replaced by 2.4.1' } });
    expect(clean(page)).toContain('Hidden from customer page: Replaced by 2.4.1');
  });

  it('an open dialog of All packages keeps its text while the release is read again', async () => {
    const { page, fixture, api, frames } = await show();
    await press(fixture, page, 'All packages');
    await press(fixture, page, 'Add packages');
    const name = () => dialog()!.querySelector<HTMLInputElement>('app-manual-package-list input')!;
    name().value = 'postgresql';
    name().dispatchEvent(new Event('input'));
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ state: { type: 'reading', done: 1, total: 3 }, questions: [], packages: [], roots: [] })));
    frames.next(releaseEvent);
    await settle(fixture, 350);
    expect(name().value).toBe('postgresql');
    api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ questions: [ring], packages: rows, change_key: 'k3' })));
    frames.next(releaseEvent);
    await settle(fixture, 350);
    expect(name().value).toBe('postgresql');
    await press(fixture, dialog()!, 'Save');
    expect(api.saveAnswers.mock.calls[0][1].answers[0]).toMatchObject({ field: 'added_packages', value: [{ name: 'postgresql' }] });
  });

  it('All packages changes a value and offers Undo', async () => {
    const { page, fixture, api, notify } = await show();
    await press(fixture, page, 'All packages');
    expect(page.querySelector('app-open-question-list')).toBeNull();
    await press(fixture, page, 'Change Name');
    await press(fixture, page, 'Save');
    expect(api.saveAnswers.mock.calls[0][1].answers).toEqual([expect.objectContaining({ package: 'gateway@2.4.0', field: 'name' })]);
    notify.successWithUndo.mock.calls[0][1]();
    await settle(fixture);
    expect(api.undoAnswers).toHaveBeenCalledWith('r1', 'g1', { evaluation: 'e1', change_key: 'k2' });
    expect(page.querySelector('app-package-values')).not.toBeNull();
  });

  it('disables the back button of the phone header while a changed value is saved', async () => {
    const { page, fixture, api } = await show();
    api.saveAnswers.mockReturnValue(NEVER);
    await press(fixture, page, 'All packages');
    await press(fixture, page, 'Change Name');
    const back = page.querySelector<HTMLButtonElement>('.page-layout__phone-back')!;
    expect(back.disabled).toBe(false);
    await press(fixture, page, 'Save');
    expect(back.disabled).toBe(true);
  });

  describe('saves outside the question list', () => {
    async function openLicenseOfRing(context: Awaited<ReturnType<typeof show>>) {
      const { page, fixture } = context;
      await press(fixture, page, 'All packages');
      await type(fixture, 'app-all-packages input[type=search]', 'ring');
      page.querySelector<HTMLElement>('app-all-packages [role=treeitem]')!.click();
      await settle(fixture);
      await press(fixture, page, 'Add License');
      await choose(fixture, 'license');
      await typeLicense(fixture, 'ISC');
    }

    it('a changed value closes its question, the other ticks stay and nothing else is loaded', async () => {
      const context = await show();
      const { page, fixture, api, notify } = context;
      for (const label of ['ring 0.17.8', 'hyper 1.4.0', 'zlib 1.3']) check(page, `Select ${label}`)!.click();
      await openLicenseOfRing(context);
      expect(fixture.componentInstance.canDeactivate()).not.toBe(true);
      await press(fixture, page, 'Save');
      expect(notify.successWithUndo.mock.calls[0][0]).toBe('Saved: ISC');
      expect(fixture.componentInstance.canDeactivate()).toBe(true);
      await press(fixture, page, 'To fix');
      expect(rowNames(page)).toEqual(['hyper', 'zlib']);
      expect(heading(page)).toBe('License of hyper');
      expect(find(page, 'Answer selected, 2 questions')).toBeDefined();
      await settle(fixture, 350);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(1);
      notify.successWithUndo.mock.calls[0][1]();
      await settle(fixture, 350);
      expect(rowNames(page)).toEqual(['ring', 'hyper', 'zlib']);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(1);
    });

    it('Undo in Changes waits for a running save and loads nothing else', async () => {
      const { page, fixture, api, notify } = await show();
      api.undoAnswers.mockReturnValueOnce(of(savedPage([ring, hyper, zlib], [buildPackageRow('ring@0.17.8', { question_count: 1 })])));
      const saved = new Subject<SaveAnswersResponse>();
      api.saveAnswers.mockReturnValueOnce(saved);
      await press(fixture, page, 'Save and next');
      await clickReleaseMenuEntry(fixture, page, 'Changes (1)');
      await press(fixture, dialog()!, 'Undo License: MIT, ring');
      expect(api.undoAnswers).not.toHaveBeenCalled();
      const reply = savedPage([hyper, zlib], [], 'g2');
      saved.next({ ...reply, sbom: { ...reply.sbom, evaluation: 'e2' } });
      await settle(fixture);
      expect(api.undoAnswers).toHaveBeenCalledExactlyOnceWith('r1', 'g1', { evaluation: 'e2', change_key: 'k2' });
      expect(notify.success).toHaveBeenCalledWith('Undone');
      await settle(fixture, 350);
      expect(api.getReleaseSbom).toHaveBeenCalledTimes(1);
      expect(find(page, 'Save and next')!.disabled).toBe(false);
    });

    it('Undo in Changes shows the question again when none was left', async () => {
      const { page, fixture, api } = await show({ questions: [ring] });
      api.saveAnswers.mockReturnValueOnce(of(savedPage([])));
      await press(fixture, page, 'Save');
      expect(clean(page)).toContain('Nothing is missing');
      await clickReleaseMenuEntry(fixture, page, 'Changes (1)');
      await press(fixture, dialog()!, 'Undo License: MIT, ring');
      expect(heading(page)).toBe('License of ring');
    });

    it('asks before the page is left with a changed value that is not saved, until its package is gone', async () => {
      const { page, fixture, api, frames, confirm } = await show({ questions: [] });
      await press(fixture, page, 'Change Name');
      await type(fixture, 'app-package-value-change input', 'gateway-server');
      fixture.componentInstance.canDeactivate();
      expect(confirm).toHaveBeenCalledTimes(1);
      api.getReleaseSbom.mockReturnValue(of(buildSbomPage({ packages: rows.slice(1) })));
      frames.next(releaseEvent);
      await settle(fixture, 350);
      expect(fixture.componentInstance.canDeactivate()).toBe(true);
    });
  });

  it('a package opens its first question', async () => {
    const { page, fixture } = await show({
      getReleaseSbom: () => of(buildSbomPage({ questions: [ring, zlib], packages: rows.map((row) => (row.id === 'zlib@1.3' ? { ...row, question_count: 1 } : row)), roots: ['zlib@1.3'], state: { type: 'ready', open_questions: 2, open_questions_can_change: false, all_packages_known: true } })),
    });
    await press(fixture, page, 'All packages');
    await press(fixture, page, 'Show question');
    expect(heading(page)).toBe('License of zlib');
  });
});
