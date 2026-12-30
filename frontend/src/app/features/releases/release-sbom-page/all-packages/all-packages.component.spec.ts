/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { Observable, Subject, of } from 'rxjs';
import type { AnswerPackage, AnswersRequest, HistoryAnswer, ReleaseSbomResponse, SaveAnswersResponse, SbomPackageDetails } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { buildReleaseSummary } from '@shared/releases/release.testing';
import { preloadLicenseLists } from '@shared/spdx-license-search-box/license-lists-loader.testing';
import type { ReleaseAnswerContext } from '../release-answer-context';
import { buildAnswerContext, releaseSbomPageTestActions } from '../release-sbom-page-actions.testing';
import { buildOpenQuestion, buildPackageDetails, buildPackageRow, buildSaveAnswersReply, buildSbomPage, mockPhoneWidth } from '../sbom-page.testing';
import { AllPackagesComponent } from './all-packages.component';
import { fillFreeLicenseParts } from './license-parts';

const { clean, dialog, fieldOf, find, press, removeDialogs, settle, type, typeLicense } = releaseSbomPageTestActions;
const packages = [
  buildPackageRow('gateway@2.4.0', { license: 'MIT', depends_on: ['axum@0.8.1', 'zlib@1.3', 'postgresql@16'] }),
  buildPackageRow('axum@0.8.1', { license: 'MIT', depends_on: ['hyper@1.4.0'] }),
  buildPackageRow('hyper@1.4.0', { license: 'Apache-2.0', depends_on: ['rustls@0.23.0'] }),
  buildPackageRow('rustls@0.23.0', { license: 'ISC', depends_on: ['ring@0.17.8'] }),
  buildPackageRow('ring@0.17.8', { license: null, question_count: 1 }),
  buildPackageRow('zlib@1.3', { license: 'Zlib' }),
  buildPackageRow('postgresql@16', { delivered: false }),
  buildPackageRow('config@1', { license: 'MIT', from_product_settings: true }),
];
const sbomPage = buildSbomPage({
  packages,
  roots: ['gateway@2.4.0'],
  product_license: 'EUPL-1.2',
  licenses: [{ expression: 'MIT', packages: 3 }, { expression: 'Apache-2.0', packages: 1 }, { expression: 'ISC', packages: 1 }, { expression: 'Zlib', packages: 1 }],
  totals: { licenses: { done: 6, total: 7 }, creators: { done: 7, total: 7 }, contents: { done: 7, total: 7 } },
});
const reply = buildSaveAnswersReply(sbomPage);

async function show(context: Partial<ReleaseAnswerContext> = {}, page: ReleaseSbomResponse = sbomPage, details: Partial<SbomPackageDetails> = {}) {
  const api = {
    getReleasePackage: vi.fn((_release: string, id: string) => of(buildPackageDetails(id, { license: { value: 'MIT', source: { type: 'manifest', path: 'Cargo.toml' } }, ...details }))),
    saveAnswers: vi.fn((_release: string, _answers: AnswersRequest): Observable<SaveAnswersResponse> => of(reply)),
    undoAnswers: vi.fn(() => of(reply)),
  };
  TestBed.configureTestingModule({
    imports: [AllPackagesComponent],
    providers: [provideRouter([]), { provide: SbomApiService, useValue: api }],
  });
  const fixture = TestBed.createComponent(AllPackagesComponent);
  const answers = buildAnswerContext(context, api);
  fixture.componentRef.setInput('context', answers);
  fixture.componentRef.setInput('page', page);
  fixture.componentRef.setInput('barColorLicenses', fillFreeLicenseParts([], page.licenses));
  document.body.appendChild(fixture.nativeElement);
  await settle(fixture);
  return { fixture, api, answers, element: fixture.nativeElement as HTMLElement };
}

const names = (root: ParentNode) => [...root.querySelectorAll('[role=treeitem] .name')].map(clean);
const row = (root: ParentNode, name: string) => [...root.querySelectorAll<HTMLElement>('[role=treeitem]')].find((item) => clean(item.querySelector('.name')) === name)!;
const key = async (fixture: Parameters<typeof settle>[0], item: HTMLElement, pressed: string) => {
  item.dispatchEvent(new KeyboardEvent('keydown', { key: pressed, bubbles: true }));
  await settle(fixture);
};

describe('AllPackagesComponent', () => {
  beforeAll(preloadLicenseLists, 60_000);

  afterEach(() => {
    removeDialogs();
    document.querySelectorAll('app-all-packages').forEach((element) => element.remove());
  });

  it('license bar: one part per license, a click filters the list, All shows it again', async () => {
    const { fixture, element } = await show();
    const legend = [...element.querySelectorAll('app-license-package-filter [role=tab]')].map(clean);
    expect(legend).toEqual(['All 7', 'MIT 3', 'Apache-2.0 1', 'ISC 1', 'Zlib 1', 'No license 1']);
    await press(fixture, element, 'MIT 3');
    expect(find(element, 'MIT 3')!.getAttribute('aria-selected')).toBe('true');
    expect(names(element)).toEqual(['axum', 'config', 'gateway']);
    await press(fixture, element, 'No license 1');
    expect(names(element)).toEqual(['ring']);
    await press(fixture, element, 'All 7');
    expect(names(element)).toContain('zlib');
  });

  it('license bar: selects All when the chosen license disappears, also after the license is back', async () => {
    const { fixture, element } = await show();
    await press(fixture, element, 'ISC 1');
    fixture.componentRef.setInput('page', { ...sbomPage, licenses: sbomPage.licenses.filter(({ expression }) => expression !== 'ISC') });
    await settle(fixture);
    expect([...element.querySelectorAll('app-license-package-filter [aria-selected=true]')].map(clean)).toEqual(['All 6']);
    fixture.componentRef.setInput('page', sbomPage);
    await settle(fixture);
    expect([...element.querySelectorAll('app-license-package-filter [aria-selected=true]')].map(clean)).toEqual(['All 7']);
    expect(names(element)).toContain('gateway');
  });

  it('filters packages with unknown dependencies and packages without CPE or registry address', async () => {
    const { fixture, element } = await show({}, {
      ...sbomPage,
      packages: packages.map((row) => ({ ...row, dependencies_unknown: row.id.startsWith('zlib'), lacks_cpe_and_registry: /^(zlib|config)/.test(row.id) })),
    });
    const select = () => element.querySelector<HTMLElement>('gr-select button')!;
    const options = () => [...document.querySelectorAll<HTMLElement>('[role="option"]')];
    select().click();
    await settle(fixture);
    expect(options().map(clean)).toEqual(['All packages (8)', 'Unknown dependencies (1)', 'Without CPE or registry (2)']);
    options()[2].click();
    await settle(fixture);
    expect(names(element)).toEqual(['config', 'zlib']);
    fixture.componentInstance.showAllForFilter('unknown_dependencies');
    await settle(fixture);
    expect(names(element)).toEqual(['zlib']);
    expect(clean(select())).toContain('Unknown dependencies (1)');
  });

  it('keeps the chosen filter without a match and selects the first match of an opened filter', async () => {
    const withUnknown = (...unknown: string[]) => ({ ...sbomPage, packages: packages.map((row) => ({ ...row, dependencies_unknown: unknown.includes(row.id) })) });
    const { fixture, element } = await show({}, withUnknown('zlib@1.3', 'axum@0.8.1'));
    await press(fixture, element, 'Change product license');
    fixture.componentInstance.showAllForFilter('unknown_dependencies');
    await settle(fixture);
    expect(names(element)).toEqual(['axum', 'zlib']);
    expect(row(element, 'axum').getAttribute('aria-selected')).toBe('true');
    expect(element.querySelector('app-package-value-change')).toBeNull();
    expect(clean(element.querySelector('app-package-values h2'))).toBe('axum 0.8.1');

    fixture.componentRef.setInput('page', withUnknown());
    await settle(fixture);
    expect(clean(element.querySelector('gr-select button'))).toContain('Unknown dependencies (0)');
    expect(clean(element.querySelector('gr-empty-state'))).toBe('No package found');
    expect(names(element)).toEqual([]);

    element.querySelector<HTMLElement>('gr-select button')!.click();
    await settle(fixture);
    [...document.querySelectorAll<HTMLElement>('[role="option"]')].find((option) => clean(option) === 'All packages (8)')!.click();
    await settle(fixture);
    expect(names(element)).toContain('gateway');
    expect(element.querySelector('gr-select')).toBeNull();
  });

  it('the package page names unknown dependencies with the reason', async () => {
    const { fixture, element } = await show({}, sbomPage, { unknown_dependency_reason: { type: 'missing_dependencies', path: 'deps/vendor.lock' } });
    row(element, 'axum').click();
    await settle(fixture);
    expect(clean(element.querySelector('app-package-values'))).toContain('Dependencies Unknown');
    expect(clean(element.querySelector('app-package-values'))).toContain('vendor.lock does not list all of them');
  });

  it('license bar: has a text list for screen readers and hides the colored bar', async () => {
    const { element } = await show();
    expect(element.querySelector('gr-segmented-bar')!.getAttribute('aria-hidden')).toBe('true');
    expect(element.querySelector('[role=tablist][aria-label="Packages per license"]')).not.toBeNull();
    expect([...element.querySelectorAll('app-license-package-filter [role=tab] i')].every((color) => color.getAttribute('aria-hidden') === 'true')).toBe(true);
  });

  it('shows the dependency tree with the first level open and opens more with the arrow keys', async () => {
    const { fixture, element } = await show();
    expect(names(element)).toEqual(['gateway', 'axum', 'zlib', 'Built from your configuration', 'Needed, but not delivered']);
    expect(clean(row(element, 'axum').querySelector('.second-line'))).toBe('MIT · 0.8.1');
    await key(fixture, row(element, 'axum'), 'ArrowRight');
    expect(names(element).slice(0, 4)).toEqual(['gateway', 'axum', 'hyper', 'zlib']);
    await key(fixture, row(element, 'axum'), 'ArrowRight');
    expect(document.activeElement).toBe(row(element, 'hyper'));
    await key(fixture, row(element, 'hyper'), 'ArrowLeft');
    expect(document.activeElement).toBe(row(element, 'axum'));
    await key(fixture, row(element, 'axum'), 'ArrowLeft');
    expect(names(element)).not.toContain('hyper');
  });

  it('shows the groups Built from your configuration and Needed, but not delivered', async () => {
    const { fixture, element } = await show();
    row(element, 'Built from your configuration').click();
    row(element, 'Needed, but not delivered').click();
    await settle(fixture);
    expect(names(element).slice(-4)).toEqual(['Built from your configuration', 'config', 'Needed, but not delivered', 'postgresql']);
  });

  it('search finds a package and shows its path', async () => {
    const { fixture, element } = await show();
    await type(fixture, element.querySelector('input[type=search]'), 'ring');
    expect(names(element)).toEqual(['ring']);
    expect(clean(element.querySelector('.second-line'))).toBe('gateway › … 3 more … › ring · 0.17.8');
    await type(fixture, element.querySelector('input[type=search]'), 'no such package');
    expect(clean(element)).toContain('No package found');
  });

  it('opens the parents of a found package after the search is cleared', async () => {
    const { fixture, element } = await show();
    await type(fixture, element.querySelector('input[type=search]'), 'ring');
    row(element, 'ring').click();
    await settle(fixture);
    expect(clean(element.querySelector('app-package-values h2'))).toBe('ring 0.17.8');
    await type(fixture, element.querySelector('input[type=search]'), '');
    expect(names(element)).toContain('ring');
    expect(row(element, 'ring').getAttribute('aria-selected')).toBe('true');
  });

  it('draws only the visible rows of 5,000 packages', async () => {
    const many = Array.from({ length: 5000 }, (_, index) => buildPackageRow(`crate-${index}@1.0.0`));
    const root = buildPackageRow('root@1', { depends_on: many.map(({ id }) => id) });
    const { element } = await show({}, buildSbomPage({ packages: [root, ...many], roots: ['root@1'] }));
    expect(element.querySelectorAll('[role=treeitem]').length).toBeLessThan(120);
    expect(row(element, 'crate-0').getAttribute('aria-setsize')).toBe('5000');
  });

  it('phones show the first 20 rows, Show all adds the others and search finds them', async () => {
    mockPhoneWidth();
    const packages = Array.from({ length: 40 }, (_, index) => buildPackageRow(`package-${index + 1}@1`));
    const { fixture, element } = await show({}, buildSbomPage({ packages, roots: packages.map(({ id }) => id) }));
    expect(names(element)).toHaveLength(20);
    await type(fixture, element.querySelector('input[type=search]'), 'package-30');
    expect(names(element)).toEqual(['package-30']);
    await type(fixture, element.querySelector('input[type=search]'), 'package');
    await press(fixture, element, 'Show all 40');
    expect(names(element)).toHaveLength(40);
    expect(clean(document.activeElement)).toContain('package-21');
  });

  it('the product license has Change next to the license bar and offers other releases, none ticked', async () => {
    const other = buildReleaseSummary({ id: 'r0', version: '2.3.0' });
    const { fixture, element, api, answers } = await show({ otherReleases: [other] });
    expect(clean(element.querySelector('app-license-package-filter header'))).toContain('Product license EUPL-1.2');
    await press(fixture, element, 'Change product license');
    expect(clean(element.querySelector('app-package-value-change h2'))).toBe('Product license');
    expect(clean(element.querySelector('app-package-value-change'))).toContain('Also for these releases');
    expect([...element.querySelectorAll<HTMLInputElement>('app-other-releases-choice input')].map(({ checked }) => checked)).toEqual([false]);
    await press(fixture, element, 'Save');
    expect(api.saveAnswers).toHaveBeenCalledWith('r1', { answers: [{ package: 'product', field: 'license', question: null, value: 'EUPL-1.2' }], evaluation: 'e1', change_key: 'k1' });
    expect(answers.showAnswerSaved).toHaveBeenCalledWith(expect.objectContaining({ savedText: 'EUPL-1.2' }), [expect.objectContaining({ package: 'product', field: 'license' })]);
  });

  it('goes back from a changed value to the package and from the package to the list', async () => {
    const { fixture, element } = await show();
    const packages = fixture.componentInstance;
    expect(packages.backLabel()).toBeUndefined();
    row(element, 'zlib').click();
    await settle(fixture);
    expect(packages.backLabel()).toBe('All packages');
    await press(fixture, element, 'Change License');
    expect(packages.backLabel()).toBe('Back');
    packages.goBack();
    await settle(fixture);
    expect(element.querySelector('app-package-value-change')).toBeNull();
    expect(packages.backLabel()).toBe('All packages');
    packages.goBack();
    await settle(fixture);
    expect(packages.backLabel()).toBeUndefined();
  });

  it('blocks the way back from a changed value only until its save ends', async () => {
    const { fixture, element, api } = await show();
    const packages = fixture.componentInstance;
    const saved = new Subject<SaveAnswersResponse>();
    api.saveAnswers.mockReturnValue(saved);
    row(element, 'zlib').click();
    await settle(fixture);
    await press(fixture, element, 'Change License');
    expect(packages.savingBlocksBack()).toBe(false);
    await press(fixture, element, 'Save');
    expect(packages.savingBlocksBack()).toBe(true);
    saved.next(reply);
    await settle(fixture);
    expect(packages.savingBlocksBack()).toBe(false);
  });

  it('goes to the first open question of a package', async () => {
    const { fixture, element } = await show();
    const opened = vi.fn();
    fixture.componentInstance.goToFirstOpenQuestion.subscribe(opened);
    await type(fixture, element.querySelector('input[type=search]'), 'ring');
    row(element, 'ring').click();
    await settle(fixture);
    expect(clean(element.querySelector('app-package-values gr-status-badge'))).toBe('1 to fix');
    await press(fixture, element, 'Show question');
    expect(opened).toHaveBeenCalledWith('ring@0.17.8');
  });

  it('shows everything without inputs to users who can not edit', async () => {
    const { element } = await show({ canEdit: false });
    expect(clean(element)).toContain('Cargo.toml');
    expect([...element.querySelectorAll('button')].map((button) => clean(button)).filter((text) => /Change|Add|Not part/.test(text))).toEqual([]);
  });

  it('Not part of the product needs a reason and offers other releases, none ticked', async () => {
    const other = buildReleaseSummary({ id: 'r0', version: '2.3.0' });
    const { fixture, element, api, answers } = await show({ otherReleases: [other] });
    expect(find(element, 'Not part of the product')).toBeUndefined();
    row(element, 'zlib').click();
    await settle(fixture);
    await press(fixture, element, 'Not part of the product');
    await press(fixture, dialog()!, 'Leave out');
    expect(api.saveAnswers).not.toHaveBeenCalled();
    const [box] = dialog()!.querySelectorAll<HTMLInputElement>('app-other-releases-choice input');
    expect(box.checked).toBe(false);
    box.click();
    await type(fixture, dialog()!.querySelector('textarea'), ' Only a test tool ');
    await press(fixture, dialog()!, 'Leave out');
    expect(api.saveAnswers).toHaveBeenCalledWith('r1', {
      answers: [{ package: 'zlib@1.3', field: 'included', question: null, value: false, reason: 'Only a test tool' }], other_release_ids: ['r0'], evaluation: 'e1', change_key: 'k1',
    });
    expect(answers.showAnswerSaved).toHaveBeenCalledExactlyOnceWith(expect.anything(), [expect.objectContaining({ package: 'zlib@1.3', field: 'included' })]);
    expect(dialog()).toBeNull();
  });

  it('Add packages asks name, version, license, creator, purl or CPE', async () => {
    const { fixture, element, api } = await show();
    await press(fixture, element, 'Add packages');
    for (const [label, value] of [['Name', 'openssl'], ['Version', '3.4.0'], ['Creator', 'OpenSSL'], ['Website or email of the creator', 'https://openssl.org'], ['Package URL', 'openssl']]) {
      await type(fixture, fieldOf(dialog()!, label), value);
    }
    await press(fixture, dialog()!, 'Save');
    expect(api.saveAnswers).not.toHaveBeenCalled();
    await type(fixture, fieldOf(dialog()!, 'Package URL'), 'pkg:generic/openssl@3.4.0');
    await typeLicense(fixture, 'Apache-2');
    await press(fixture, dialog()!, 'Save');
    expect(api.saveAnswers).not.toHaveBeenCalled();
    await typeLicense(fixture, 'apache-2.0');
    await press(fixture, dialog()!, 'Save');
    expect(api.saveAnswers.mock.calls[0][1].answers).toEqual([{
      package: 'gateway@2.4.0', field: 'added_packages', question: 'inside',
      value: [{ name: 'openssl', version: '3.4.0', license: 'Apache-2.0', author: 'OpenSSL <https://openssl.org>', purl: 'pkg:generic/openssl@3.4.0' }],
    }]);
  });

  it('Needed, but not delivered asks license and creator at once', async () => {
    const { fixture, element, api } = await show();
    await press(fixture, element, 'Add packages');
    await press(fixture, dialog()!, 'Needed, but not delivered');
    await type(fixture, fieldOf(dialog()!, 'Name'), 'postgresql');
    await type(fixture, fieldOf(dialog()!, 'Minimum version'), '16');
    await typeLicense(fixture, 'postgresql');
    await type(fixture, fieldOf(dialog()!, 'Creator'), 'PostgreSQL');
    await press(fixture, dialog()!, 'Save');
    expect(api.saveAnswers).not.toHaveBeenCalled();
    await type(fixture, fieldOf(dialog()!, 'Website or email of the creator'), 'https://www.postgresql.org');
    await press(fixture, dialog()!, 'Save');
    expect(api.saveAnswers.mock.calls[0][1].answers[0]).toMatchObject({
      question: 'not-delivered', value: [{ name: 'postgresql', version: '16', license: 'PostgreSQL', author: 'PostgreSQL <https://www.postgresql.org>' }],
    });
  });

  const saved = (question: string, packages: AnswerPackage[]): HistoryAnswer => ({
    package: 'gateway', field: 'added_packages', question, value: { type: 'packages', package_count: packages.length }, reason: null, full_typed_value: packages,
  });
  const openssl = { name: 'openssl', version: '3.4.0', author: 'OpenSSL <https://openssl.org>', license: 'Apache-2.0' };

  async function openAddedPackage() {
    const shown = await show({}, sbomPage, { answers: [saved('inside', [openssl])] });
    await press(shown.fixture, shown.element, 'Add packages');
    return shown;
  }

  async function reload({ fixture, api }: Awaited<ReturnType<typeof show>>, page: ReleaseSbomResponse, details: Partial<SbomPackageDetails> = {}) {
    api.getReleasePackage.mockImplementation((_release: string, id: string) => of(buildPackageDetails(id, details)));
    fixture.componentRef.setInput('page', { ...page, packages: [...page.packages] });
    await settle(fixture);
  }

  it('Add packages removes the only package added before', async () => {
    const { fixture, api } = await openAddedPackage();
    await press(fixture, dialog()!, 'Remove openssl');
    await press(fixture, dialog()!, 'Save');
    expect(api.saveAnswers.mock.calls[0][1].answers).toEqual([{ package: 'gateway@2.4.0', field: 'added_packages', question: 'inside', value: [] }]);
  });

  it('Add packages keeps the packages added before', async () => {
    const { fixture, api } = await openAddedPackage();
    expect(fieldOf(dialog()!, 'Name')!.value).toBe('openssl');
    await press(fixture, dialog()!, 'Add package');
    const second = [...dialog()!.querySelectorAll('.package')][1];
    await type(fixture, fieldOf(second, 'Name'), 'zstd');
    await press(fixture, dialog()!, 'Save');
    expect(api.saveAnswers.mock.calls[0][1].answers[0].value).toEqual([openssl, { name: 'zstd', version: '' }]);
  });

  it('Add packages keeps typed packages after a reload and warns about a list that changed meanwhile', async () => {
    const shown = await openAddedPackage();
    await type(shown.fixture, fieldOf(dialog()!, 'Name'), 'openssl-fips');
    await reload(shown, sbomPage, { answers: [saved('inside', [openssl])] });
    expect(fieldOf(dialog()!, 'Name')!.value).toBe('openssl-fips');
    expect(clean(dialog())).not.toContain('The saved value changed');
    await reload(shown, sbomPage, { answers: [saved('inside', [openssl, { name: 'zstd', version: '1.5' }])] });
    expect(fieldOf(dialog()!, 'Name')!.value).toBe('openssl-fips');
    expect(clean(dialog())).toContain('The saved value changed while the form was open. Save to replace it with the new input.');
  });

  it('Add packages shows the newest list without a warning while nothing is typed', async () => {
    const shown = await openAddedPackage();
    await reload(shown, sbomPage, { answers: [saved('inside', [openssl, { name: 'zstd', version: '1.5' }])] });
    expect(dialog()!.querySelectorAll('.package')).toHaveLength(2);
    expect(clean(dialog())).not.toContain('The saved value changed');
  });

  it('Add packages keeps both lists while the kind is switched and saves both', async () => {
    const { fixture, api } = await openAddedPackage();
    await type(fixture, fieldOf(dialog()!, 'Name'), 'openssl-fips');
    await press(fixture, dialog()!, 'Needed, but not delivered');
    await type(fixture, fieldOf(dialog()!, 'Name'), 'postgresql');
    await press(fixture, dialog()!, 'Inside');
    expect(fieldOf(dialog()!, 'Name')!.value).toBe('openssl-fips');
    await press(fixture, dialog()!, 'Save');
    expect(api.saveAnswers.mock.calls[0][1].answers).toEqual([
      { package: 'gateway@2.4.0', field: 'added_packages', question: 'inside', value: [{ ...openssl, name: 'openssl-fips' }] },
      { package: 'gateway@2.4.0', field: 'added_packages', question: 'not-delivered', value: [{ name: 'postgresql', version: '' }] },
    ]);
  });

  it.each([['Not part of the product', 'textarea', 'Leave out'], ['Add packages', 'app-manual-package-list input', 'Save']])('%s stays with its package after that package is gone', async (action, field, save) => {
    const shown = await show();
    const { fixture, element, api } = shown;
    row(element, 'zlib').click();
    await settle(fixture);
    await press(fixture, element, action);
    await type(fixture, dialog()!.querySelector(field), 'Typed for zlib');
    const newer = packages.filter(({ id }) => id !== 'zlib@1.3');
    await reload(shown, { ...sbomPage, packages: [...newer, buildPackageRow('zlib@1.3.1', { license: 'Zlib' })] });
    expect(clean(element.querySelector('app-package-values h2'))).toContain('gateway');
    expect(dialog()!.querySelector<HTMLInputElement>(field)!.value).toBe('Typed for zlib');
    expect(clean(dialog())).toContain('zlib 1.3 is no longer in this release.');
    await press(fixture, dialog()!, save);
    expect(api.saveAnswers).not.toHaveBeenCalled();
    await reload(shown, sbomPage);
    await press(fixture, dialog()!, save);
    expect(api.saveAnswers.mock.calls[0][1].answers[0].package).toBe('zlib@1.3');
  });

  it.each([
    ['Not part of the product', 'textarea', 'Leave out', 'Failed to save the answer'],
    ['Add packages', 'app-manual-package-list input', 'Save', 'Failed to save the packages'],
  ])('a failed save of %s is named after the page is left', async (action, field, save, failureText) => {
    const { fixture, element, api } = await show();
    const failure = vi.spyOn(TestBed.inject(NotifyService), 'failure');
    const saved = new Subject<SaveAnswersResponse>();
    api.saveAnswers.mockReturnValueOnce(saved);
    row(element, 'zlib').click();
    await settle(fixture);
    await press(fixture, element, action);
    await type(fixture, dialog()!.querySelector(field), 'Typed for zlib');
    await press(fixture, dialog()!, save);
    fixture.destroy();
    const error = new ApiError('Database is down', 500);
    saved.error(error);
    expect(failure).toHaveBeenCalledExactlyOnceWith(failureText, error);
  });

  describe('Change of a value that another person changed', () => {
    const owner = { type: 'answer', user: 'owner', reason: null } as const;
    const lockFile = buildOpenQuestion({ package: 'gateway@2.4.0', field: 'contents', kind: { type: 'source_unavailable' }, question: 'lock-file:a.lock', file: 'a.lock' });
    const listed = (count: number, first: Partial<AnswerPackage> = {}): Partial<SbomPackageDetails> => ({
      answers: [{
        package: 'gateway', field: 'contents', question: lockFile.question, value: { type: 'packages', package_count: count }, reason: null, displayed_question: lockFile,
        full_typed_value: { packages: Array.from({ length: count }, (_, index) => ({ ...(!index && first), name: `package-${index}`, version: '1' })) },
      }],
    });
    const newerValue = 'The saved value changed while the form was open. Save to replace it with the new input.';
    const form = (element: ParentNode) => clean(element.querySelector('app-package-value-change'));
    const lastInput = (element: ParentNode) => [...element.querySelectorAll<HTMLInputElement>('app-package-value-change form input:not([type=radio])')].at(-1);
    const values: [string, Partial<SbomPackageDetails>, Partial<SbomPackageDetails>, string][] = [
      ['License', { license: { value: 'ISC', source: owner } }, { license: { value: 'MIT', source: owner } }, 'MIT'],
      ['Creator', { creator: { name: 'Acme', email_or_url: 'https://acme.example', source: owner } }, { creator: { name: 'Acme', email_or_url: 'https://acme.org', source: owner } }, 'https://acme.org'],
      ['Source URL', { source_url: 'https://acme.example/a' }, { source_url: 'https://acme.example/b' }, 'https://acme.example/b'],
      ['a.lock', listed(12, { license: 'ISC' }), listed(15, { license: 'MIT' }), '15 packages'],
    ];

    it.each(values)('%s: shows the newest value without a warning while nothing is typed', async (label, before, after, newest) => {
      const shown = await show({}, sbomPage, before);
      await press(shown.fixture, shown.element, `Change ${label}`);
      await reload(shown, sbomPage, after);
      const list = shown.element.querySelectorAll('app-package-value-change .package');
      expect(list.length ? `${list.length} packages` : lastInput(shown.element)!.value).toBe(newest);
      expect(form(shown.element)).not.toContain(newerValue);
      await press(shown.fixture, shown.element, 'Save');
      expect(shown.api.saveAnswers).toHaveBeenCalledTimes(1);
    });

    it.each(values)('%s: warns only after a change of this value', async (label, before, after) => {
      const shown = await show({}, sbomPage, before);
      const { fixture, element, api } = shown;
      await press(fixture, element, `Change ${label}`);
      if (label === 'License') await typeLicense(fixture, 'Zlib');
      else await type(fixture, lastInput(element), label === 'a.lock' ? 'info@acme.example' : 'https://typed.example');
      await reload(shown, sbomPage, before);
      await reload(shown, sbomPage, { ...before, cpe: 'cpe:2.3:a:acme:gateway:2.4.0' });
      expect(form(element)).not.toContain(newerValue);
      await reload(shown, sbomPage, after);
      expect(form(element)).toContain(newerValue);
      await press(fixture, element, 'Save');
      expect(api.saveAnswers).toHaveBeenCalledTimes(1);
    });

    it('warns about a newer product license', async () => {
      const shown = await show();
      await press(shown.fixture, shown.element, 'Change product license');
      await typeLicense(shown.fixture, 'ISC');
      await reload(shown, sbomPage);
      expect(form(shown.element)).not.toContain(newerValue);
      await reload(shown, { ...sbomPage, product_license: 'MIT' });
      expect(form(shown.element)).toContain(newerValue);
    });

    it('warns after the typed value was left and opened again', async () => {
      const shown = await show();
      const { fixture, element } = shown;
      await press(fixture, element, 'Change Name');
      await type(fixture, fieldOf(element, 'Name'), 'gateway-server');
      row(element, 'zlib').click();
      await settle(fixture);
      await reload(shown, sbomPage, { name: { value: 'gateway-api', source: owner } });
      row(element, 'gateway').click();
      await settle(fixture);
      await press(fixture, element, 'Change Name');
      expect(fieldOf(element, 'Name')!.value).toBe('gateway-server');
      expect(form(element)).toContain(newerValue);
      await press(fixture, element, 'Back');
      await press(fixture, element, 'Change Name');
      expect(form(element)).not.toContain(newerValue);
    });

    it('does not warn about the typed value itself, saved without a reply', async () => {
      const shown = await show();
      await press(shown.fixture, shown.element, 'Change Name');
      await type(shown.fixture, fieldOf(shown.element, 'Name'), 'gateway-server');
      await reload(shown, sbomPage, { name: { value: 'gateway-server', source: owner } });
      expect(form(shown.element)).not.toContain(newerValue);
    });

    it('does not warn about the typed list itself, returned with its fields in another order', async () => {
      const shown = await show({}, sbomPage, listed(1));
      const { fixture, element, api } = shown;
      await press(fixture, element, 'Change a.lock');
      await typeLicense(fixture, 'MIT');
      await reload(shown, sbomPage, listed(1, { license: 'MIT' }));
      expect(form(element)).not.toContain(newerValue);
      await press(fixture, element, 'Save');
      expect(api.saveAnswers.mock.calls[0][1].answers[0].value).toEqual({ packages: [{ name: 'package-0', version: '1', license: 'MIT' }] });
    });

    it('can not save for a package that is gone', async () => {
      const shown = await show();
      const { fixture, element, api } = shown;
      row(element, 'zlib').click();
      await settle(fixture);
      await press(fixture, element, 'Change Name');
      await type(fixture, fieldOf(element, 'Name'), 'zlib-ng');
      await reload(shown, { ...sbomPage, packages: packages.filter(({ id }) => id !== 'zlib@1.3') });
      expect(form(element)).toContain('zlib 1.3 is no longer in this release.');
      await press(fixture, element, 'Save');
      expect(api.saveAnswers).not.toHaveBeenCalled();
      expect(fieldOf(element, 'Name')!.value).toBe('zlib-ng');
      await reload(shown, sbomPage);
      await press(fixture, element, 'Save');
      expect(api.saveAnswers).toHaveBeenCalledTimes(1);
    });

    it.each<[string, Partial<SbomPackageDetails>, Partial<SbomPackageDetails>]>([
      ['a.lock', listed(2), {}],
      ['Source URL', { source_url: 'https://acme.example' }, { delivered: false }],
    ])('%s: can not save a value that the release no longer has', async (label, before, after) => {
      const shown = await show({}, sbomPage, before);
      await press(shown.fixture, shown.element, `Change ${label}`);
      await reload(shown, sbomPage, after);
      expect(form(shown.element)).toContain('This value is no longer in this release.');
      await press(shown.fixture, shown.element, 'Save');
      expect(shown.api.saveAnswers).not.toHaveBeenCalled();
    });

    it('asks the question again after another person undid the answer', async () => {
      const shown = await show({}, sbomPage, listed(2));
      await press(shown.fixture, shown.element, 'Change a.lock');
      await reload(shown, { ...sbomPage, questions: [lockFile] });
      expect(shown.element.querySelector('app-package-value-change input:checked')).toBeNull();
      expect(form(shown.element)).not.toContain(newerValue);
      await press(shown.fixture, shown.element, 'Save');
      expect(shown.api.saveAnswers).not.toHaveBeenCalled();
    });

    it('saves typed contents again after another person undid the answer', async () => {
      const shown = await show({}, sbomPage, listed(2));
      await press(shown.fixture, shown.element, 'Change a.lock');
      await type(shown.fixture, lastInput(shown.element), 'info@acme.example');
      await reload(shown, { ...sbomPage, questions: [lockFile] });
      expect(form(shown.element)).toContain(newerValue);
      await press(shown.fixture, shown.element, 'Save');
      expect(shown.api.saveAnswers).toHaveBeenCalledTimes(1);
    });
  });

  it('Used by shows a limited number and starts again for the next package', async () => {
    const users = Array.from({ length: 60 }, (_, index) => buildPackageRow(`user${index}@1`, { license: 'MIT', depends_on: ['zlib@1.3', 'ring@0.17.8'] }));
    const { fixture, element } = await show({}, { ...sbomPage, packages: [...packages, ...users] });
    const count = () => element.querySelectorAll('.users button').length;
    await type(fixture, element.querySelector('input[type=search]'), 'zlib');
    row(element, 'zlib').click();
    await settle(fixture);
    await press(fixture, element, '56 more');
    expect(count()).toBe(56);
    await type(fixture, element.querySelector('input[type=search]'), 'ring');
    row(element, 'ring').click();
    await settle(fixture);
    expect(count()).toBe(6);
  });

  it('No license counts the packages that its filter shows', async () => {
    const declaredOnly = packages.map((entry) => (entry.id === 'zlib@1.3' ? { ...entry, question_count: 1 } : entry));
    const { fixture, element } = await show({}, { ...sbomPage, packages: declaredOnly, totals: { ...sbomPage.totals, licenses: { done: 5, total: 7 } } });
    await press(fixture, element, 'No license 1');
    expect(names(element)).toEqual(['ring']);
  });
});
