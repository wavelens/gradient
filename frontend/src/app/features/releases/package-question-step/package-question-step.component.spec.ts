/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { NEVER, Observable, Subject, of, throwError } from 'rxjs';
import type { OpenQuestion, ProjectLockFileParser, SbomPackageDetails, SbomPreview } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { provideDelayedLicenseLists } from '@shared/spdx-license-search-box/license-lists-loader.testing';
import { releaseSbomPageTestActions } from '../release-sbom-page/release-sbom-page-actions.testing';
import type { OpenQuestionWithNonSpdxNamesAndSameShortPaths } from '../release-sbom-page/open-sbom-questions-by-kind';
import { buildOpenQuestion } from '../release-sbom-page/sbom-page.testing';
import { PackageQuestionStep } from './package-question-step.component';
import { QuestionDraft, createInitialValuesFromFirstSuggestion } from './question-draft';

const names: Record<string, string> = { 'ring@0.17.8': 'ring', 'ring-core@0.17.8': 'ring-core', 'gateway@2.4.0': 'gateway', 'rustls@0.23': 'rustls', 'hyper@1': 'hyper' };

const ring = buildOpenQuestion({
  file: 'LICENSE',
  suggestions: [{ value: 'ISC AND OpenSSL', found_in: 'LICENSE', confidence: 0.98, invalid_spdx_expression: false }],
  same_license_file: ['ring-core@0.17.8'],
});
const lockFile = buildOpenQuestion({ package: 'gateway@2.4.0', kind: { type: 'unknown_lock_file' }, field: 'contents', question: 'lock-file:deps/custom.lock', file: 'deps/custom.lock' });
const reader: ProjectLockFileParser = {
  id: 'p7', name: 'Acme columns', file_pattern: 'custom.lock', managed: false, is_wasm: false, built_in: false,
  settings: { separator: 'whitespace', columns: ['version', 'name'] },
};

function details(id: string, fields: Partial<SbomPackageDetails> = {}): SbomPackageDetails {
  return {
    id, name: { value: names[id] ?? id, source: { type: 'derivation' } }, store_paths: [], files: [], file_count: 0,
    path_from_product: ['gateway@2.4.0', 'hyper@1', 'rustls@0.23', id], depends_on: [], delivered: true, license_files: [], answers: [], release_scope: { type: 'all_products' }, ...fields,
  };
}

const tick = () => new Promise<void>((resolve) => setTimeout(resolve));

function setup(question: OpenQuestionWithNonSpdxNamesAndSameShortPaths, inputs: Record<string, unknown> = {}, getReleasePackage: (release: string, id: string) => unknown = (_release, id) => of(details(id))) {
  const api = { getReleasePackage: vi.fn(getReleasePackage), previewLockFile: vi.fn(() => NEVER), previewSbomFile: vi.fn((_release: string, _file: File): Observable<SbomPreview> => of({ product_name: 'hexyl', product_version: '0.16.0', package_count: 42 })) };
  TestBed.configureTestingModule({ imports: [PackageQuestionStep], providers: [{ provide: SbomApiService, useValue: api }] });
  const fixture = TestBed.createComponent(PackageQuestionStep);
  const values = {
    project: 'acme', task: 'gateway', release: 'r1', evaluation: 'e1', question, heading: 'License of ring',
    nameOf: (id: string) => names[id] ?? id, packageNameWithVersion: (id: string) => names[id] ?? id, canEdit: true, draft: createInitialValuesFromFirstSuggestion(question), manufacturer: { name: 'Acme GmbH', managed: false },
    ...inputs,
  };
  for (const [name, value] of Object.entries(values)) fixture.componentRef.setInput(name, value);
  fixture.detectChanges();
  const element = fixture.nativeElement as HTMLElement;
  const text = () => element.textContent?.replace(/\s+/g, ' ').trim() ?? '';
  const button = (label: string) => [...element.querySelectorAll('button')].find((candidate) => releaseSbomPageTestActions.clean(candidate) === label);
  const set = (changes: Partial<QuestionDraft>) => {
    fixture.componentInstance.draft.update((draft) => ({ ...draft, ...changes }));
    fixture.detectChanges();
  };
  return { fixture, api, element, text, button, set, step: fixture.componentInstance };
}

describe('PackageQuestionStep', () => {
  it('shows package, path from the product, file and the suggestion with its place', () => {
    const { element, text } = setup(ring);
    expect(element.querySelector('h2')?.textContent).toContain('License of ring');
    expect(text()).toContain('gateway');
    expect(text()).toContain('1 more');
    expect(text()).toContain('ISC AND OpenSSL');
    expect(text()).toContain('Found in LICENSE, 98 % match');
    expect(element.querySelector<HTMLInputElement>('input[type=radio]')?.checked).toBe(true);
  });

  it('checks Also for ring-core by default', async () => {
    const { step, element, text, fixture } = setup(ring);
    await tick();
    fixture.detectChanges();
    expect(text()).toContain('Also for ring-core, which has the same LICENSE');
    element.querySelector<HTMLInputElement>('gr-checkbox input')!.click();
    expect(step.draft().manualPackageTicks).toEqual({ 'ring-core@0.17.8': false });
  });

  it('drops a tick set by hand when the license changes and the other package has a looked-up license', async () => {
    const { step, element, text, fixture } = setup({ ...ring, other_package_licenses_by_id: { 'ring-core@0.17.8': 'Apache-2.0' } });
    await tick();
    fixture.detectChanges();
    expect(text()).toContain('which has the same LICENSE. Looked-up license: Apache-2.0');
    const checkbox = element.querySelector<HTMLInputElement>('gr-checkbox input')!;
    expect(checkbox.checked).toBe(false);
    checkbox.click();
    expect(step.draft().manualPackageTicks).toEqual({ 'ring-core@0.17.8': true });
    element.querySelectorAll<HTMLInputElement>('input[type=radio]')[1].click();
    expect(step.draft().manualPackageTicks).toEqual({});
  });

  it('names all packages that share the question', () => {
    const { text } = setup({ ...lockFile, other_package_ids: ['ring@0.17.8', 'rustls@0.23'] });
    expect(text()).toContain('Same file in ring and rustls');
  });

  describe('files that remain', () => {
    const showRemaining = (files: { lock_files: number; programs: number; lock_file_paths: string[]; program_paths: string[] }) => {
      const shown = setup({ ...ring, field: 'contents', kind: { type: 'remaining_source_folder_files', ...files }, file: null, suggestions: [] });
      const paths = () => [...shown.element.querySelectorAll('app-remaining-source-files ul')].map((list) => [...list.querySelectorAll('li')].map((row) => row.textContent?.trim()));
      return { ...shown, paths };
    };
    const lockFiles = (count: number) => Array.from({ length: count }, (_, index) => `src/examples/${index}/deps.lock`);

    it('names only the kinds that remain, with their paths', () => {
      const one = showRemaining({ lock_files: 1, programs: 0, lock_file_paths: ['src!/linux-7.3/deps.lock'], program_paths: [] });
      expect(one.text()).toContain('1 more lock file, without its own question');
      expect(one.text()).not.toContain('0 more');
      expect(one.paths()).toEqual([['linux-7.3/deps.lock']]);
      TestBed.resetTestingModule();
      const both = showRemaining({ lock_files: 1, programs: 2, lock_file_paths: ['src/deps.lock'], program_paths: ['src/bin/a', 'src/bin/b'] });
      expect(both.text()).toContain('2 more programs, without their own question');
      expect(both.paths()).toEqual([['src/deps.lock'], ['src/bin/a', 'src/bin/b']]);
    });

    it('shows the first paths, the rest with Show all and focuses the first new one', () => {
      const { button, paths, fixture, element } = showRemaining({ lock_files: 11, programs: 0, lock_file_paths: lockFiles(11), program_paths: [] });
      document.body.append(element);
      expect(paths()[0]).toHaveLength(5);
      button('Show all 11')!.click();
      fixture.detectChanges();
      expect(paths()[0]).toHaveLength(11);
      expect(button('Show all 11')).toBeUndefined();
      expect(document.activeElement?.textContent?.trim()).toBe('src/examples/5/deps.lock');
      element.remove();
    });

    it('says how many paths the server left out', () => {
      const { button, paths, fixture } = showRemaining({ lock_files: 250, programs: 0, lock_file_paths: lockFiles(200), program_paths: [] });
      button('Show 200 of 250')!.click();
      fixture.detectChanges();
      expect(paths()[0].slice(-2)).toEqual(['src/examples/199/deps.lock', 'and 50 more']);
    });
  });

  it('Save and next emits, a missing input is named first and keeps the text', () => {
    const { step, button, text, set, fixture } = setup(ring);
    const saved = vi.fn();
    step.save.subscribe(saved);
    button('Save and next')!.click();
    expect(saved).toHaveBeenCalledTimes(1);
    set({ choice: 'own_license', licenseName: 'Firmware', licenseText: '' });
    button('Save and next')!.click();
    fixture.detectChanges();
    expect(saved).toHaveBeenCalledTimes(1);
    expect(text()).toContain('Paste the text of the license');
    expect(step.draft().licenseName).toBe('Firmware');
  });

  describe('Save and next while the license lists load', () => {
    const missingLicense = { ...ring, suggestions: [], other_package_licenses_by_id: { 'ring-core@0.17.8': 'Apache-2.0' } };
    const showLicense = async (fields: Partial<QuestionDraft> = {}, typed = 'mit') => {
      const lists = provideDelayedLicenseLists();
      const shown = setup(missingLicense, { draft: { ...createInitialValuesFromFirstSuggestion(missingLicense), choice: 'license', ...fields } });
      const saved = vi.fn();
      shown.step.save.subscribe(() => saved(shown.step.draft().license));
      const settle = () => releaseSbomPageTestActions.settle(shown.fixture);
      const typeLicense = (text: string) => releaseSbomPageTestActions.type(shown.fixture, shown.element.querySelector('app-spdx-license-search-box input'), text);
      const save = async () => {
        shown.button('Save and next')!.click();
        await settle();
      };
      const isWaiting = () => shown.button('Save and next')!.getAttribute('aria-busy') === 'true';
      const alert = () => releaseSbomPageTestActions.clean(shown.element.querySelector('form > [role=alert]'));
      await settle();
      await typeLicense(typed);
      return { ...shown, lists, saved, settle, typeLicense, save, isWaiting, alert };
    };

    it('saves by itself once the lists are loaded', async () => {
      const { lists, saved, save, isWaiting, alert, settle } = await showLicense();
      await save();
      expect(saved).not.toHaveBeenCalled();
      expect(isWaiting()).toBe(true);
      expect(alert()).toBe('');
      lists.arrive();
      await settle();
      expect(saved).toHaveBeenCalledExactlyOnceWith('MIT');
      expect(isWaiting()).toBe(false);
    });

    it('does not save the earlier license in place of the typed one', async () => {
      const { lists, saved, save, settle } = await showLicense({ license: 'MIT', typedLicense: 'MIT' }, 'isc');
      await save();
      expect(saved).not.toHaveBeenCalled();
      lists.arrive();
      await settle();
      expect(saved).toHaveBeenCalledExactlyOnceWith('ISC');
    });

    it('keeps a tick set by hand after typing the license', async () => {
      const { lists, saved, save, settle, element, step } = await showLicense();
      element.querySelector<HTMLInputElement>('gr-checkbox input')!.click();
      await settle();
      expect(step.draft().manualPackageTicks).toEqual({ 'ring-core@0.17.8': true });
      await save();
      lists.arrive();
      await settle();
      expect(saved).toHaveBeenCalledTimes(1);
      expect(step.draft().manualPackageTicks).toEqual({ 'ring-core@0.17.8': true });
    });

    it('names an unknown license and does not save', async () => {
      const { lists, saved, save, isWaiting, alert, settle, text, element } = await showLicense({}, 'unknown');
      element.querySelector('app-spdx-license-search-box input')!.dispatchEvent(new Event('focusout', { bubbles: true }));
      await save();
      lists.arrive();
      await settle();
      expect(saved).not.toHaveBeenCalled();
      expect(isWaiting()).toBe(false);
      expect(alert()).toBe('Enter a license');
      expect(text()).toContain('"unknown" is not a known license');
    });

    it('shows an error and stops waiting when the lists cannot be loaded, the next click saves the typed text', async () => {
      const { lists, saved, save, isWaiting, settle, element } = await showLicense();
      await save();
      lists.fail();
      await settle();
      expect(saved).not.toHaveBeenCalled();
      expect(isWaiting()).toBe(false);
      expect(releaseSbomPageTestActions.clean(element.querySelector('app-spdx-license-search-box [role=alert]'))).toBe('Failed to load the license list');
      await save();
      expect(saved).toHaveBeenCalledExactlyOnceWith('mit');
    });

    it.each([
      ['license', ({ typeLicense }: Awaited<ReturnType<typeof showLicense>>) => typeLicense('isc')],
      ['question', ({ fixture }: Awaited<ReturnType<typeof showLicense>>) => fixture.componentRef.setInput('question', { ...missingLicense, package: 'ring-core@0.17.8' })],
    ])('forgets the click when the %s changes', async (_name, change) => {
      const shown = await showLicense();
      await shown.save();
      await change(shown);
      await shown.settle();
      expect(shown.isWaiting()).toBe(false);
      shown.lists.arrive();
      await shown.settle();
      expect(shown.saved).not.toHaveBeenCalled();
    });

    it('waits for the license of a listed package, not for a list without licenses', async () => {
      const lists = provideDelayedLicenseLists();
      const { fixture, element, button, step, set } = setup({ ...ring, kind: { type: 'required_software_not_delivered' }, field: 'added_packages', suggestions: [], same_license_file: [] });
      const saved = vi.fn();
      step.save.subscribe(saved);
      set({ choice: 'packages', packages: [{ name: 'zlib', version: '1.3' }] });
      await releaseSbomPageTestActions.settle(fixture);
      button('Save and next')!.click();
      expect(saved).toHaveBeenCalledTimes(1);
      await releaseSbomPageTestActions.type(fixture, element.querySelector('app-spdx-license-search-box input'), 'mit');
      button('Save and next')!.click();
      expect(saved).toHaveBeenCalledTimes(1);
      lists.arrive();
      await releaseSbomPageTestActions.settle(fixture);
      expect(saved).toHaveBeenCalledTimes(2);
      expect(step.draft().packages[0].license).toBe('MIT');
    });
  });

  it('names the releases an answer applies to beside Save', () => {
    const actions = () => releaseSbomPageTestActions.clean(element.querySelector('form > .actions'));
    const productLicense: OpenQuestion = { ...ring, package: 'product', release_scope: { type: 'this_release_only' } };
    const { element, fixture, set } = setup(ring);
    expect(actions()).toBe('Save and next Skip All products of this project');
    fixture.componentRef.setInput('question', productLicense);
    fixture.detectChanges();
    expect(actions()).toContain('Only this release');
    const setScope = (belowVersion: string | null) => {
      fixture.componentRef.setInput('question', { ...productLicense, release_scope: { type: 'this_release_and_later', below_version: belowVersion } });
      fixture.detectChanges();
    };
    setScope(null);
    expect(actions()).toBe('Save and next Skip This release and later ones');
    setScope('3.0.0');
    expect(actions()).toBe('Save and next Skip This release and later versions below 3.0.0');
    const releasesByVersion = [{ id: 'r0', version: '2.3.0' }, { id: 'r1', version: '2.4.0' }, { id: 'r2', version: '3.0.0' }, { id: 'next', version: null }];
    fixture.componentRef.setInput('releasesByVersion', releasesByVersion);
    set({ otherReleases: ['r0'] });
    expect(actions()).toBe('Save and next Skip This release and later versions below 3.0.0, also 2.3.0');
    set({ otherReleases: ['r2'] });
    expect(actions()).toBe('Save and next Skip This release and later ones');
  });

  it.each([
    ['links to the page that the server names', { registry: 'crates.io', address: 'https://crates.io/crates/ring/0.17.8' }, ['Package page on crates.io', 'https://crates.io/crates/ring/0.17.8']],
    ['has no link without a page', null, undefined],
  ])('a creator question %s', async (_name, registry_page, expected) => {
    const creator = buildOpenQuestion({ package: 'ring@0.17.8', kind: { type: 'missing_creator' }, field: 'creator' });
    const { element, fixture } = setup(creator, {}, (_release, id) => of(details(id, { purl: 'pkg:cargo/ring@0.17.8', registry_page })));
    await tick();
    fixture.detectChanges();
    const link = element.querySelector<HTMLAnchorElement>('header a');
    expect(link ? [link.textContent, link.href] : undefined).toEqual(expected);
  });

  describe('uploaded SBOM before saving', () => {
    const file = new File(['{}'], 'supplier.cdx.json');
    const choose = async (reply?: Observable<SbomPreview>) => {
      const shown = setup(lockFile);
      if (reply) shown.api.previewSbomFile.mockReturnValue(reply);
      shown.set({ choice: 'upload_sbom', file });
      await releaseSbomPageTestActions.settle(shown.fixture);
      const summary = () => releaseSbomPageTestActions.clean(shown.element.querySelector('p[role=status]'));
      const alert = () => releaseSbomPageTestActions.clean(shown.element.querySelector('[role=alert]'));
      return { ...shown, summary, alert };
    };

    it('shows product, version and number of packages and reads the file once', async () => {
      const { api, summary, set, fixture } = await choose();
      expect(summary()).toBe('hexyl 0.16.0, 42 packages');
      set({ reason: 'x' });
      await releaseSbomPageTestActions.settle(fixture);
      expect(api.previewSbomFile).toHaveBeenCalledExactlyOnceWith('r1', file);
    });

    it('a file that names no product shows the number of packages', async () => {
      const { summary } = await choose(of({ product_name: null, product_version: null, package_count: 1 }));
      expect(summary()).toBe('1 package');
    });

    it('can be saved while the file is read', async () => {
      const { summary, button, step } = await choose(NEVER);
      const saved = vi.fn();
      step.save.subscribe(saved);
      expect(summary()).toBe('Reading the file');
      button('Save and next')!.click();
      expect(saved).toHaveBeenCalledTimes(1);
    });

    it('an unreadable file is named before saving', async () => {
      const { summary, alert } = await choose(throwError(() => new ApiError('The file is no SBOM', 400)));
      expect(summary()).toBe('');
      expect(alert()).toBe('The file is no SBOM');
    });
  });

  it('asks for the company name of an own license only when it is empty', () => {
    const { element, set, fixture } = setup(ring);
    set({ choice: 'own_license' });
    const labels = () => [...element.querySelectorAll('label')].map((label) => label.textContent?.trim());
    expect(labels()).not.toContain('Company');
    fixture.componentRef.setInput('manufacturer', { name: null, managed: false });
    fixture.detectChanges();
    expect(labels().some((label) => label?.startsWith('Company'))).toBe(true);
  });

  it('shows a manufacturer from the server configuration without a way to change it', () => {
    const question = buildOpenQuestion({ package: 'product', kind: { type: 'manufacturer' }, field: 'creator' });
    const { element, text, button, step, fixture } = setup(question, { manufacturer: { name: 'Acme GmbH', contact: null, managed: true } });
    const saved = vi.fn();
    step.save.subscribe(saved);
    const reason = 'This item is managed by the server configuration and cannot be changed here.';
    expect(element.querySelector<HTMLInputElement>('#manufacturer-contact')).toMatchObject({ disabled: true, title: reason });
    expect(text()).toContain(reason);
    button('Save and next')!.click();
    fixture.detectChanges();
    expect(saved).not.toHaveBeenCalled();
    expect(releaseSbomPageTestActions.clean(element.querySelector('[role=alert]'))).toContain(reason);
  });

  it('an own license needs the company name of the server configuration', () => {
    const { element, set, button, step } = setup(ring, { manufacturer: { name: null, managed: true } });
    const saved = vi.fn();
    step.save.subscribe(saved);
    set({ choice: 'own_license', company: 'Acme', licenseName: 'Firmware', licenseText: 'x' });
    expect(element.querySelector<HTMLInputElement>('#own-license-company')!.disabled).toBe(true);
    button('Save and next')!.click();
    expect(saved).not.toHaveBeenCalled();
  });

  it('offers the upload of a program', () => {
    expect(setup(lockFile).element.querySelector('input[value=upload_reader]')).not.toBeNull();
  });

  it('tells license files of two source folders apart', async () => {
    const files = [{ path: 'srcs.0!/LICENSE', text: 'one' }, { path: 'srcs.1!/LICENSE', text: 'two' }, { path: 'srcs.1!/COPYING', text: 'three' }];
    const { element, fixture } = setup(ring, {}, (_release, id) => of(details(id, { license_files: files, files: files.map(({ path }) => ({ path, size: 1, executable: false, archive: false })), file_count: 3 })));
    await tick();
    fixture.detectChanges();
    expect([...element.querySelectorAll('header summary')].map((summary) => summary.textContent)).toEqual(['Read srcs.0/LICENSE', 'Read srcs.1/LICENSE', 'Read COPYING']);
    expect([...element.querySelectorAll('app-package-details li')].map((file) => file.textContent)).toEqual(['srcs.0/LICENSE', 'srcs.1/LICENSE', 'COPYING']);
  });

  it('fills an own license with the known name and the text of the only license file', async () => {
    const question = { ...ring, suggestions: [], non_spdx_license_names: [{ value: 'Acme firmware license', found_in: 'nixpkgs', invalid_spdx_expression: true }, { value: 'Vendor terms', found_in: 'README', invalid_spdx_expression: true }] };
    const files = [{ path: 'src/LICENSE.txt', text: 'You may use it.' }];
    const { step, element, text, fixture } = setup(question, {}, (_release, id) => of(details(id, { license_files: files })));
    await tick();
    fixture.detectChanges();
    expect(text()).toContain('License name in nixpkgs: Acme firmware license');
    expect(text()).toContain('License name in README: Vendor terms');
    element.querySelector<HTMLInputElement>('input[value=own_license]')!.click();
    expect(step.draft()).toMatchObject({ choice: 'own_license', licenseName: 'Acme firmware license', licenseText: 'You may use it.' });
    step.draft.update((draft) => ({ ...draft, licenseText: 'Changed' }));
    fixture.detectChanges();
    element.querySelector<HTMLInputElement>('input[value=license]')!.click();
    fixture.detectChanges();
    element.querySelector<HTMLInputElement>('input[value=own_license]')!.click();
    expect(step.draft().licenseText).toBe('Changed');
  });

  it('For files named holds custom.lock', () => {
    const { element, set } = setup(lockFile);
    set({ choice: 'choose_columns' });
    const label = [...element.querySelectorAll('label')].find((candidate) => candidate.textContent?.includes('For files named'))!;
    expect(label).toBeTruthy();
    expect(setupDraftFileName(lockFile)).toBe('custom.lock');
  });

  it('changes from columns to a program, keeps the file name and focuses Choose program', async () => {
    const preview = { lines: ['openssl'], packages: [], guess: { separator: 'whitespace', columns: ['name'], without_versions: true }, package_count: 1, unread_lines: [], error: null };
    const { step, button, set, fixture, api } = setup(lockFile);
    api.previewLockFile.mockImplementation(() => of(preview) as never);
    set({ choice: 'choose_columns', filePattern: 'deps-*.lock' });
    await tick();
    fixture.detectChanges();
    button('Use a program')!.click();
    fixture.detectChanges();
    expect(step.draft()).toMatchObject({ choice: 'upload_reader', filePattern: 'deps-*.lock' });
    expect(button('Use a program')).toBeUndefined();
    expect(document.activeElement).toBe(button('Choose program'));
  });

  it('a name with a reader offers Change that reader and Only in gateway', () => {
    const { step, button, text, set } = setup(lockFile, { readers: [reader] });
    set({ choice: 'choose_columns' });
    expect(text()).toContain('Already read by Acme columns');
    expect(text()).toContain('Only in gateway');
    button('Change that reader')!.click();
    expect(step.draft()).toMatchObject({ changedReader: 'p7', columns: reader.settings });
  });

  it('does not save a second reader for the same name', () => {
    const { step, button, text, set, fixture } = setup(lockFile, { readers: [reader] });
    const saved = vi.fn();
    step.save.subscribe(saved);
    set({ choice: 'choose_columns', columns: { separator: 'whitespace', columns: ['name', 'version'] } });
    button('Save and next')!.click();
    fixture.detectChanges();
    expect(saved).not.toHaveBeenCalled();
    expect(text()).toContain('Change that reader or tick Only in gateway');
    set({ onlyInPackage: true });
    button('Save and next')!.click();
    expect(saved).toHaveBeenCalled();
  });

  it('Checksum missing has only Read again', () => {
    const { step, element, button } = setup(buildOpenQuestion({ kind: { type: 'checksum_unavailable' }, field: 'contents' }));
    const again = vi.fn();
    step.readAgain.subscribe(again);
    button('Read again')!.click();
    expect(again).toHaveBeenCalled();
    expect(button('Save and next')).toBeUndefined();
    expect(element.querySelector('input')).toBeNull();
    expect(releaseSbomPageTestActions.clean(element.querySelector('p.fact'))).toMatch(/^The file is gone from the caches\.(?!.*release again)/);
    expect(element.querySelector('gr-label-help button, gr-label-help a')).not.toBeNull();
  });

  describe('earlier answer about libraries', () => {
    const program = (id: string, earlier?: string[]) => buildOpenQuestion({
      package: id, kind: { type: 'static_libraries_linked', libraries: ['libcap-2.76', 'musl-1.2.5'], unreadable_libraries: [] }, field: 'contents', question: 'static-libraries',
      suggestions: earlier ? [{ value: JSON.stringify({ libraries: earlier }), found_in: 'earlier answer', invalid_spdx_expression: false }] : [],
    });
    const facts = (element: HTMLElement) => [...element.querySelectorAll('header .fact')].map(releaseSbomPageTestActions.clean);

    it.each<[string[], string, boolean[]]>([
      [['musl-1.2.4'], 'musl-1.2.4', [false, false]],
      [['libcap-2.76', 'musl-1.2.5'], 'libcap-2.76 and musl-1.2.5', [true, true]],
      [['musl-1.2.5'], 'musl-1.2.5', [false, true]],
      [[], 'None of these', []],
    ])('%j is shown and ticked in the current list', async (earlier, expected, ticked) => {
      const { fixture, element } = setup(program('ring@0.17.8', earlier));
      await releaseSbomPageTestActions.settle(fixture);
      expect(facts(element)).toEqual([`Your earlier answer: ${expected}`]);
      expect([...element.querySelectorAll<HTMLInputElement>('gr-checkbox input')].map(({ checked }) => checked)).toEqual(ticked);
    });

    it('saves an empty list only after None of these is chosen', () => {
      const { step, element, button, text, fixture } = setup(program('ring@0.17.8'));
      const saved = vi.fn();
      step.save.subscribe(saved);
      button('Save and next')!.click();
      fixture.detectChanges();
      expect(saved).not.toHaveBeenCalled();
      expect(text()).toContain('Choose a library or None of these');
      element.querySelector<HTMLInputElement>('input[type=radio][value=no_libraries]')!.click();
      fixture.detectChanges();
      expect(element.querySelector('gr-checkbox')).toBeNull();
      button('Save and next')!.click();
      expect(saved).toHaveBeenCalledOnce();
    });

    it('names the libraries that could not be read', () => {
      const question = program('ring@0.17.8');
      const kind = { type: 'static_libraries_linked' as const, libraries: ['musl-1.2.5', 'zlib-1.3.1'], unreadable_libraries: ['zlib-1.3.1'] };
      const { element } = setup({ ...question, kind });
      expect([...element.querySelectorAll('gr-checkbox')].map(releaseSbomPageTestActions.clean)).toEqual(['musl-1.2.5', 'zlib-1.3.1 (could not be read)']);
    });

    it('the form for several programs names their earlier answers', () => {
      const questions = [program('ring@0.17.8', []), program('hyper@1', []), program('rustls@0.23', ['musl-1.2.4']), program('gateway@2.4.0')];
      const { element } = setup(program('ring@0.17.8'), { sameAnswerFor: questions });
      expect(facts(element)).toEqual(['ring, hyper, rustls and gateway', 'Your earlier answer for ring and hyper: None of these', 'Your earlier answer for rustls: musl-1.2.4']);
    });
  });

  it('viewer sees questions without inputs', () => {
    const { element, text, button } = setup(ring, { canEdit: false });
    expect(element.querySelector('input, textarea')).toBeNull();
    expect(button('Save and next')).toBeUndefined();
    expect(text()).toContain('ISC AND OpenSSL');
  });

  it('keeps the shown license text while a newer build loads', async () => {
    const replies: Subject<SbomPackageDetails>[] = [];
    const { fixture, text } = setup(ring, {}, () => {
      replies.push(new Subject());
      return replies.at(-1);
    });
    replies[0].next(details('ring@0.17.8', { license_files: [{ path: 'LICENSE', text: 'isc text' }] }));
    await tick();
    fixture.detectChanges();
    expect(text()).toContain('isc text');
    fixture.componentRef.setInput('evaluation', 'e2');
    fixture.detectChanges();
    await tick();
    fixture.detectChanges();
    expect(replies.length).toBe(2);
    expect(text()).toContain('isc text');
  });

  it('a late answer about an earlier package never replaces the newer one', async () => {
    const replies = new Map<string, Subject<SbomPackageDetails>>();
    const { fixture, text } = setup(ring, {}, (_release, id) => {
      replies.set(id, new Subject());
      return replies.get(id)!;
    });
    fixture.componentRef.setInput('question', buildOpenQuestion({ package: 'rustls@0.23' }));
    fixture.detectChanges();
    replies.get('rustls@0.23')!.next(details('rustls@0.23', { license_files: [{ path: 'LICENSE-MIT', text: 'mit text' }] }));
    replies.get('ring@0.17.8')!.next(details('ring@0.17.8', { license_files: [{ path: 'OLD', text: 'old text' }] }));
    await tick();
    fixture.detectChanges();
    expect(text()).toContain('mit text');
    expect(text()).not.toContain('old text');
  });

  it('offers other releases only for the license of the product', () => {
    const otherReleases = [{ id: 'r0', version: '2.3.0' }];
    const product = buildOpenQuestion({ package: 'product' });
    const { text, fixture } = setup(product, { otherReleases });
    expect(text()).toContain('Also for these releases');
    fixture.componentRef.setInput('question', ring);
    fixture.detectChanges();
    expect(text()).not.toContain('Also for these releases');
  });
});

function setupDraftFileName(question: OpenQuestion): string {
  return createInitialValuesFromFirstSuggestion(question).filePattern;
}
