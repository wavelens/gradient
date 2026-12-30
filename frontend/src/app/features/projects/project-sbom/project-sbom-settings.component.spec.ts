/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, provideRouter } from '@angular/router';
import { NEVER, Observable, Subject, of, throwError } from 'rxjs';
import type {
  CacheSubscriptionItem, LockFileParser, LockFilePreview, ManufacturerRequest, ManufacturerResponse, Permission, ProjectFilePattern, ProjectLicense,
} from '@core/models';
import { projectRouteStub } from '@core/resolvers/access-route.testing';
import { ApiError } from '@core/services/api.service';
import { BreadcrumbsService } from '@core/services/breadcrumbs.service';
import { ConfigService } from '@core/services/config.service';
import { NotifyService } from '@core/services/notify.service';
import { ProjectsService } from '@core/services/projects.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { ConfirmRequest, ConfirmService } from '@shared/confirm';
import { ProjectSbomSettingsComponent } from './project-sbom-settings.component';

const buildLicense = (id: string, fields: Partial<ProjectLicense> = {}): ProjectLicense =>
  ({ id, license_ref: `LicenseRef-Acme-${id}`, name: `${id} license`, text: `Text of ${id}`, managed: false, ...fields });
const buildReader = (id: string | null, file_pattern: string, fields: Partial<LockFileParser> = {}): LockFileParser =>
  ({ id, name: `Columns of ${file_pattern}`, file_pattern, pname: null, settings: null, managed: false, is_wasm: false, built_in: false, ...fields });
const columns: NonNullable<LockFileParser['settings']> = { separator: 'whitespace', columns: ['name', 'version'] };
const buildCache = (name: string, fields: Partial<CacheSubscriptionItem> = {}) =>
  ({ id: name, name, display_name: `${name} cache`, public: false, mode: 'ReadWrite', status: 'active', managed: false, sign_outputs: true, approvers: [], ...fields }) as CacheSubscriptionItem;

interface Answers {
  permissions?: Permission[];
  manufacturer?: Partial<ManufacturerResponse>;
  licenses?: ProjectLicense[];
  readers?: LockFileParser[];
  patterns?: ProjectFilePattern[];
  caches?: CacheSubscriptionItem[];
}

function setup(answers: Answers = {}) {
  const manufacturer: ManufacturerResponse = { name: 'Acme GmbH', contact: 'info@acme.example', security_contact: null, signing_cache: null, managed: false, ...answers.manufacturer };
  const preview: LockFilePreview = { lines: ['openssl 3.0.1'], packages: [], guess: columns, package_count: 1, unread_lines: [], error: null };
  const sbom = {
    getManufacturer: vi.fn(() => of(manufacturer)),
    saveManufacturer: vi.fn((_project: string, changes: ManufacturerRequest): Observable<ManufacturerResponse> => of({ ...manufacturer, ...changes })),
    getCustomLicenses: vi.fn(() => of(answers.licenses ?? [])),
    createCustomLicense: vi.fn((_project: string, license: Partial<ProjectLicense>): Observable<ProjectLicense> => of(buildLicense('new', license))),
    updateCustomLicense: vi.fn((_project: string, id: string, changes: Partial<ProjectLicense>): Observable<ProjectLicense> => of(buildLicense(id, changes))),
    deleteCustomLicense: vi.fn((_project: string, _id: string): Observable<unknown> => of({})),
    getLockFileParsers: vi.fn(() => of(answers.readers ?? [])),
    createLockFileParser: vi.fn((_project: string, reader: Partial<LockFileParser>) => of(buildReader('new', reader.file_pattern!, reader))),
    updateLockFileParser: vi.fn((_project: string, id: string, changes: Partial<LockFileParser>) => of(buildReader(id, changes.file_pattern ?? 'custom.lock', changes))),
    deleteLockFileParser: vi.fn(() => of({})),
    checkLockFileParser: vi.fn((_project: string, _wasm: string): Observable<{ file_names: string[] }> => of({ file_names: ['acme.lock'] })),
    previewSampleLockFile: vi.fn(() => of(preview)),
    getProjectFilePatterns: vi.fn(() => of(answers.patterns ?? [])),
    createFilePattern: vi.fn((_project: string, pattern: Partial<ProjectFilePattern>) => of({ managed: false, executable: false, archive: false, ...pattern } as ProjectFilePattern)),
    updateFilePattern: vi.fn((_project: string, file_pattern: string, changes: Partial<ProjectFilePattern>) => of({ file_pattern, managed: false, executable: false, archive: false, ...changes } as ProjectFilePattern)),
    deleteFilePattern: vi.fn(() => of({})),
  };
  const permissions = answers.permissions ?? ['viewProject', 'editProducts', 'manageProjectSettings'];
  const requests: ConfirmRequest[] = [];
  const confirm = vi.fn((request: ConfirmRequest): Observable<unknown> => {
    requests.push(request);
    return request.action();
  });
  const notify = { failure: vi.fn(), success: vi.fn() };
  const getSubscribedCaches = vi.fn(() => of(answers.caches ?? [buildCache('main'), buildCache('mirror', { mode: 'ReadOnly' }), buildCache('waiting', { status: 'pending' })]));
  TestBed.configureTestingModule({
    imports: [ProjectSbomSettingsComponent],
    providers: [
      provideRouter([]),
      { provide: ActivatedRoute, useValue: projectRouteStub('acme', { managed: false, canEdit: true, canTrigger: true }, { permissions }) },
      { provide: BreadcrumbsService, useValue: { projectSettings: vi.fn(() => []) } },
      { provide: ConfigService, useValue: { execEnabled: false } },
      { provide: ProjectsService, useValue: { getSubscribedCaches } },
      { provide: SbomApiService, useValue: sbom },
      { provide: NotifyService, useValue: notify },
      { provide: ConfirmService, useValue: { confirm } },
    ],
  });
  const fixture = TestBed.createComponent(ProjectSbomSettingsComponent);
  document.body.append(fixture.nativeElement);
  const page = fixture.nativeElement as HTMLElement;

  const settle = async () => {
    for (let round = 0; round < 4; round++) {
      fixture.detectChanges();
      await new Promise((resolve) => setTimeout(resolve));
    }
    fixture.detectChanges();
  };
  const dialog = () => document.querySelector<HTMLElement>('.gr-dialog')!;
  const clean = (el: Element | null | undefined) => (el?.textContent ?? '').replace(/\s+/g, ' ').trim();
  const button = (root: HTMLElement, label: string) => [...root.querySelectorAll<HTMLButtonElement>('button')].find((el) => clean(el.querySelector('.gr-button__label') ?? el).startsWith(label) || el.ariaLabel === label);
  const click = async (root: HTMLElement, label: string) => {
    button(root, label)!.click();
    await settle();
  };
  const type = async (id: string, value: string) => {
    const input = document.getElementById(id) as HTMLInputElement;
    input.value = value;
    input.dispatchEvent(new Event('input'));
    input.dispatchEvent(new Event('blur'));
    await settle();
  };
  const row = (text: string) => [...page.querySelectorAll<HTMLElement>('gr-entry-row')].find((el) => clean(el).includes(text))!;
  const choose = async (accept: string, file: File) => {
    const chooser = dialog().querySelector<HTMLInputElement>(`input[type=file][accept="${accept}"]`)!;
    Object.defineProperty(chooser, 'files', { value: [file], configurable: true });
    chooser.dispatchEvent(new Event('change'));
    await settle();
  };
  const select = async (root: HTMLElement, id: string, label: string) => {
    root.querySelector<HTMLElement>(`#${id}`)!.click();
    await settle();
    [...document.querySelectorAll<HTMLElement>('[role=option]')].find((el) => clean(el) === label)!.click();
    await settle();
  };
  return { fixture, page, sbom, confirm, requests, notify, getSubscribedCaches, settle, dialog, clean, button, click, type, row, choose, select };
}

async function show(answers: Answers = {}) {
  const context = setup(answers);
  await context.settle();
  return context;
}

const asksOnReload = () => {
  const reload = new Event('beforeunload', { cancelable: true });
  window.dispatchEvent(reload);
  return reload.defaultPrevented;
};

const field = (id: string) => document.getElementById(id) as HTMLInputElement;

describe('ProjectSbomSettingsComponent', () => {
  afterEach(() => {
    TestBed.resetTestingModule();
    document.querySelectorAll('.cdk-overlay-container, app-project-sbom-settings').forEach((el) => el.remove());
  });

  it('saves the manufacturer, refuses a contact that is neither email nor URL', async () => {
    const { page, sbom, notify, clean, button, click, type, select } = await show();
    expect(button(page, 'Save Changes')!.disabled).toBe(true);
    await type('sbom-contact', 'info at acme');
    expect(clean(page)).toContain('Enter an email address or a website address such as https://example.com');
    await click(page, 'Save Changes');
    expect(sbom.saveManufacturer).not.toHaveBeenCalled();
    await type('sbom-contact', ' https://acme.example/help ');
    await type('sbom-security-contact', 'security@acme.example');
    await select(page, 'sbom-signing-cache', 'main cache');
    await click(page, 'Save Changes');
    expect(sbom.saveManufacturer).toHaveBeenCalledExactlyOnceWith('acme', { contact: 'https://acme.example/help', security_contact: 'security@acme.example', signing_cache: 'main' });
    expect(notify.success).toHaveBeenCalledWith('SBOM settings saved');
  });

  it('offers only caches that sign and the chosen one even without write access', async () => {
    const { page, settle, clean } = await show({ manufacturer: { signing_cache: 'mirror' } });
    page.querySelector<HTMLElement>('#sbom-signing-cache')!.click();
    await settle();
    expect([...document.querySelectorAll('[role=option]')].map(clean)).toEqual(['Not signed', 'main cache', 'mirror cache']);
  });

  it('keeps the text and shows the reason when the server refuses and keeps edits typed while saving', async () => {
    const { page, sbom, clean, click, type, settle, fixture } = await show();
    sbom.saveManufacturer.mockReturnValueOnce(throwError(() => new ApiError('Contact needs an email address', 400)));
    await type('sbom-company', 'Acme AG');
    await click(page, 'Save Changes');
    expect(clean(page)).toContain('Contact needs an email address');
    expect(field('sbom-company').value).toBe('Acme AG');

    const answer = new Subject<ManufacturerResponse>();
    sbom.saveManufacturer.mockReturnValueOnce(answer);
    await click(page, 'Save Changes');
    await type('sbom-contact', 'help@acme.example');
    answer.next({ name: 'Acme AG', contact: 'info@acme.example', managed: false });
    answer.complete();
    await settle();
    expect(field('sbom-company').value).toBe('Acme AG');
    expect(field('sbom-contact').value).toBe('help@acme.example');
    expect(fixture.componentInstance.unsaved.changed()).toBe(true);
  });

  it('asks before leaving with unsaved text', async () => {
    const { fixture, confirm, type } = await show();
    expect(fixture.componentInstance.canDeactivate()).toBe(true);
    await type('sbom-company', 'Acme AG');
    const left = vi.fn();
    (fixture.componentInstance.canDeactivate() as Observable<boolean>).subscribe(left);
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Leave Without Saving', target: 'SBOM settings' }));
  });

  it.each([
    ['Add license', 'own-license-text', 'All rights reserved'],
    ['Add reader', 'reader-file-pattern', 'custom.lock'],
    ['Add pattern', 'file-pattern', '*.xyz'],
  ])('asks before leaving or reload with text in the dialog "%s" until the user discards it', async (label, id, text) => {
    const { fixture, page, confirm, click, type, dialog } = await show();
    const { canDeactivate } = fixture.componentInstance;
    const leave = () => canDeactivate.call(fixture.componentInstance);
    await click(page, label);
    expect(leave()).toBe(true);
    expect(asksOnReload()).toBe(false);
    await type(id, text);
    expect(asksOnReload()).toBe(true);
    (leave() as Observable<boolean>).subscribe();
    expect(confirm).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ title: 'Leave Without Saving' }));
    expect(field(id).value).toBe(text);
    await click(dialog(), 'Cancel');
    await click(dialog(), 'Discard');
    expect(dialog()).toBeNull();
    expect(leave()).toBe(true);
    expect(asksOnReload()).toBe(false);
  });

  it('leaves without a question after a dialog is saved', async () => {
    const { fixture, page, click, type, dialog } = await show();
    await click(page, 'Add pattern');
    await type('file-pattern', '*.xyz');
    await click(dialog(), 'Add');
    expect(fixture.componentInstance.canDeactivate()).toBe(true);
    expect(asksOnReload()).toBe(false);
  });

  it('refuses an email address that the server refuses at the field', async () => {
    const { page, sbom, clean, click, type } = await show();
    await type('sbom-security-contact', 'a!b@c.de');
    const formField = field('sbom-security-contact').closest('gr-form-field');
    expect(clean(formField)).toContain('Enter an email address or a website address such as https://example.com');
    await click(page, 'Save Changes');
    expect(sbom.saveManufacturer).not.toHaveBeenCalled();
  });

  it('saves and removes the PGP public key', async () => {
    const saved = '-----BEGIN PGP PUBLIC KEY BLOCK-----\n\nmDMEaA==\n-----END PGP PUBLIC KEY BLOCK-----';
    const { page, sbom, click, type } = await show();
    const id = 'sbom-report-encryption-key';
    await type(id, `${saved}\n`);
    await click(page, 'Save Changes');
    expect(sbom.saveManufacturer).toHaveBeenLastCalledWith('acme', { report_encryption_key: saved });
    expect(field(id).value).toBe(saved);
    await type(id, '');
    await click(page, 'Save Changes');
    expect(sbom.saveManufacturer).toHaveBeenLastCalledWith('acme', { report_encryption_key: null });
  });

  describe('private key in the field of the PGP public key', () => {
    const id = 'sbom-report-encryption-key';
    const savedKey = '-----BEGIN PGP PUBLIC KEY BLOCK-----\n\nmDMEaA==\n-----END PGP PUBLIC KEY BLOCK-----';
    const privateKey = '-----BEGIN PGP PRIVATE KEY BLOCK-----\n\nlFgEaA==\n-----END PGP PRIVATE KEY BLOCK-----';
    const mislabeledKey = privateKey.replaceAll(' PRIVATE ', ' PUBLIC ');
    const refusal = 'This is a private key. Paste the public key.';

    const insertByBrowser = async ({ settle }: Awaited<ReturnType<typeof show>>, event: InputEventInit) => {
      const insertion = new InputEvent('beforeinput', { cancelable: true, bubbles: true, ...event });
      field(id).dispatchEvent(insertion);
      await settle();
      return !insertion.defaultPrevented;
    };

    it.each([['insertFromPaste', null], ['insertFromDrop', savedKey]])('%s never puts it into the field, the error and other values stay', async (inputType, report_encryption_key) => {
      const shown = await show({ manufacturer: { report_encryption_key } });
      const { page, sbom, clean, click, type } = shown;
      await type('sbom-company', 'Acme AG');
      expect(await insertByBrowser(shown, { inputType, data: privateKey })).toBe(false);
      expect(field(id).value).toBe(report_encryption_key ?? '');
      expect(clean(field(id).closest('gr-form-field'))).toContain(refusal);
      expect(field('sbom-company').value).toBe('Acme AG');
      await click(page, 'Save Changes');
      expect(sbom.saveManufacturer).toHaveBeenCalledExactlyOnceWith('acme', { name: 'Acme AG' });
      expect(clean(field(id).closest('gr-form-field'))).not.toContain(refusal);
    });

    it('accepts a pasted public key and removes the error', async () => {
      const shown = await show();
      await insertByBrowser(shown, { inputType: 'insertFromPaste', data: privateKey });
      expect(await insertByBrowser(shown, { inputType: 'insertFromPaste', data: savedKey })).toBe(true);
      await shown.type(id, savedKey);
      expect(shown.clean(field(id).closest('gr-form-field'))).not.toContain(refusal);
    });

    it('put together in the field is refused before a save', async () => {
      const { page, sbom, clean, button, click, type } = await show();
      await type(id, privateKey);
      expect(clean(field(id).closest('gr-form-field'))).toContain(refusal);
      expect(button(page, 'Save Changes')!.getAttribute('aria-disabled')).toBe('true');
      await click(page, 'Save Changes');
      expect(sbom.saveManufacturer).not.toHaveBeenCalled();
      await type(id, savedKey);
      await click(page, 'Save Changes');
      expect(sbom.saveManufacturer).toHaveBeenCalledExactlyOnceWith('acme', { report_encryption_key: savedKey });
    });

    it.each([['no saved key', null], ['a saved key', savedKey]])('is removed after the server refuses it with %s, other typed values stay', async (_name, report_encryption_key) => {
      const { page, sbom, clean, click, type } = await show({ manufacturer: { report_encryption_key } });
      sbom.saveManufacturer.mockReturnValueOnce(throwError(() => new ApiError(refusal, 400)));
      await type('sbom-company', 'Acme AG');
      await type(id, mislabeledKey);
      await click(page, 'Save Changes');
      expect(sbom.saveManufacturer).toHaveBeenCalledExactlyOnceWith('acme', { name: 'Acme AG', report_encryption_key: mislabeledKey });
      expect(field(id).value).toBe(report_encryption_key ?? '');
      expect(field('sbom-company').value).toBe('Acme AG');
      expect(clean(page.querySelector('gr-message-banner'))).toContain(refusal);
    });
  });

  it('explains when the customer page shows the PGP public key', async () => {
    const { clean } = await show();
    expect(clean(field('sbom-report-encryption-key').closest('gr-form-field'))).toContain('The page only shows the key, if the project has a security contact, an email address or a website.');
  });

  it('explains that customers see the normal contact without a security contact', async () => {
    const { clean } = await show();
    expect(clean(field('sbom-security-contact').closest('gr-form-field'))).toContain('The page shows the email address or website above when the field is empty.');
  });

  it('names its three lists and marks every Delete as dangerous', async () => {
    const { page } = await show({ licenses: [buildLicense('firmware')] });
    expect([...page.querySelectorAll('[role=list]')].map((list) => list.getAttribute('aria-label'))).toEqual(['Own licenses', 'Lock file readers', 'Executables and archives']);
    const deleteButtons = [...page.querySelectorAll('gr-entry-row button')].filter(({ textContent }) => textContent!.includes('Delete'));
    expect(deleteButtons.length).toBeGreaterThan(0);
    expect(deleteButtons.every(({ classList }) => classList.contains('gr-button--danger'))).toBe(true);
  });

  it('edits and deletes licenses, a used one names its packages', async () => {
    const { page, sbom, dialog, clean, click, type, row, confirm } = await show({ licenses: [buildLicense('firmware'), buildLicense('sdk')] });
    expect(clean(row('firmware license'))).toContain('LicenseRef-Acme-firmware');
    await click(row('firmware license'), 'Edit');
    expect(field('own-license-text').value).toBe('Text of firmware');
    await type('own-license-name', 'Firmware terms');
    await click(dialog(), 'Save');
    expect(sbom.updateCustomLicense).toHaveBeenCalledExactlyOnceWith('acme', 'firmware', { name: 'Firmware terms' });
    expect(clean(page)).toContain('Firmware terms');

    const reason = 'Answers for these packages use the license: zlib, openssl. Change them first.';
    sbom.deleteCustomLicense.mockReturnValueOnce(throwError(() => new ApiError(reason, 409)));
    const refused = vi.fn();
    confirm.mockImplementationOnce((request) => {
      request.action().subscribe({ error: refused });
      return of();
    });
    await click(row('Firmware terms'), 'Delete');
    expect(refused).toHaveBeenCalledWith(expect.objectContaining({ message: reason }));
    expect(row('Firmware terms')).toBeDefined();
    await click(row('Firmware terms'), 'Delete');
    expect(row('Firmware terms')).toBeUndefined();
    expect(row('sdk license').contains(document.activeElement)).toBe(true);
    await click(row('sdk license'), 'Delete');
    expect(document.activeElement).toBe(page.querySelector('h1'));
  });

  it('creates the license ID from the company and asks for a missing company once', async () => {
    const { page, sbom, dialog, click, type, button, clean } = await show({ manufacturer: { name: null } });
    await type('sbom-contact', 'help@acme.example');
    await click(page, 'Add license');
    await type('own-license-company', 'Acme GmbH');
    await type('own-license-name', 'Firmware');
    expect(button(dialog(), 'Add')!.getAttribute('aria-describedby')).not.toBeNull();
    await type('own-license-text', 'All rights reserved');
    await click(dialog(), 'Add');
    expect(sbom.saveManufacturer).toHaveBeenCalledExactlyOnceWith('acme', { name: 'Acme GmbH' });
    expect(sbom.createCustomLicense).toHaveBeenCalledExactlyOnceWith('acme', { license_ref: 'LicenseRef-Acme-GmbH-Firmware', name: 'Firmware', text: 'All rights reserved' });
    expect(dialog()).toBeNull();
    expect(field('sbom-company').value).toBe('Acme GmbH');
    expect(field('sbom-contact').value).toBe('help@acme.example');
    expect(clean(page)).toContain('LicenseRef-Acme-GmbH-Firmware');
  });

  it('names the admin when the server configuration has no company instead of asking for it', async () => {
    const { page, sbom, dialog, clean, click } = await show({ manufacturer: { name: null, managed: true } });
    await click(page, 'Add license');
    expect(clean(dialog())).toContain("The company has no name yet. An admin needs to add it in the server's configuration file.");
    expect(field('own-license-company')).toBeNull();
    expect(field('own-license-text')).toBeNull();
    expect(clean(dialog().querySelector('.gr-dialog__footer'))).toBe('Close');
    await click(dialog(), 'Close');
    expect(sbom.saveManufacturer).not.toHaveBeenCalled();
  });

  it('still adds a pasted text after a wrong file was chosen', async () => {
    const { page, sbom, dialog, click, type, choose, clean } = await show();
    await click(page, 'Add license');
    await type('own-license-name', 'Firmware');
    await type('own-license-text', 'All rights reserved');
    await choose('', new File([new Uint8Array([0, 1])], 'logo.png'));
    expect(clean(dialog())).toContain('logo.png is not a text file.');
    await type('own-license-text', 'All rights reserved.');
    expect(clean(dialog())).not.toContain('logo.png');
    await choose('', new File([new Uint8Array([0, 1])], 'logo.png'));
    await click(dialog(), 'Add');
    expect(sbom.createCustomLicense).toHaveBeenCalledExactlyOnceWith('acme', expect.objectContaining({ text: 'All rights reserved.' }));
  });

  it('reads a license text from a file and names what is wrong with it beside the field', async () => {
    const { page, dialog, click, choose, clean } = await show();
    await click(page, 'Add license');
    await choose('', new File([new Uint8Array([0, 1, 2, 255])], 'logo.png'));
    expect(clean(dialog())).toContain('logo.png is not a text file.');
    await choose('', new File(['a'.repeat(200_001)], 'long.txt'));
    expect(clean(dialog())).toContain('long.txt has more than 200,000 characters.');
    expect(field('own-license-text').value).toBe('');
    await choose('', new File(['Grüße'], 'LICENSE'));
    expect(field('own-license-text').value).toBe('Grüße');
    expect(dialog().querySelector('.field-error')).toBeNull();
  });

  it('edits columns with a sample file and uploads a reader', async () => {
    const { page, sbom, dialog, clean, click, type, row, choose } = await show({ readers: [buildReader('r1', 'custom.lock', { settings: columns })] });
    await click(row('custom.lock'), 'Edit');
    await choose('', new File(['openssl 3.0.1'], 'custom.lock'));
    expect(clean(dialog())).toContain('1 package found, every line read');
    await type('comment-prefixes', '#');
    await click(dialog(), 'Save');
    expect(sbom.updateLockFileParser).toHaveBeenCalledExactlyOnceWith('acme', 'r1', { settings: { ...columns, comment_prefixes: ['#'] } });

    await click(page, 'Add reader');
    await click(dialog(), 'Program');
    await choose('.wasm', new File(['PK'], 'reader.zip'));
    expect(clean(dialog())).toContain('This is not a WebAssembly program.');
    expect(sbom.checkLockFileParser).not.toHaveBeenCalled();
    await choose('.wasm', new File([new Uint8Array([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0])], 'acme-reader.wasm'));
    expect(field('reader-file-pattern').value).toBe('acme.lock');
    await type('reader-package', 'gateway');
    await click(dialog(), 'Add');
    expect(sbom.createLockFileParser).toHaveBeenCalledExactlyOnceWith('acme', { name: 'acme-reader.wasm', file_pattern: 'acme.lock', pname: 'gateway', wasm: 'AGFzbQEAAAA=' });
    expect(clean(row('acme.lock'))).toContain('Only in gateway');
  });

  it('tests a program with a sample file before saving', async () => {
    const { page, sbom, dialog, clean, click, choose } = await show();
    const program = new File([new Uint8Array([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0])], 'acme-reader.wasm');
    const sample = new File(['openssl 3.0.1'], 'acme.lock');
    const reply: LockFilePreview = {
      lines: [], guess: columns, package_count: 60, unread_lines: [3, 7], error: null,
      packages: [{ name: 'openssl', version: '3.0.1', license: 'Apache-2.0', creator: 'OpenSSL Foundation', dependencies: [] }],
    };
    await click(page, 'Add reader');
    await click(dialog(), 'Program');
    expect(clean(dialog())).toContain('Program template');
    expect(clean(dialog())).not.toContain('Sample file');
    await choose('.wasm', program);
    sbom.previewSampleLockFile.mockReturnValueOnce(of(reply));
    await choose('', sample);
    expect(sbom.previewSampleLockFile).toHaveBeenCalledExactlyOnceWith('acme', sample, undefined, program);
    expect(clean(dialog().querySelector('gr-table'))).toBe('PackageVersionLicenseCreatoropenssl3.0.1Apache-2.0OpenSSL Foundation');
    expect(clean(dialog().querySelector('.result'))).toBe('60 packages found, lines 3 and 7 not read, first 1 shown');

    sbom.previewSampleLockFile.mockReturnValueOnce(of({ ...reply, packages: [], package_count: 0, unread_lines: [], error: 'The program ran out of time after 10 seconds.' }));
    await choose('', new File(['openssl 3.0.1'], 'acme.lock'));
    expect(clean(dialog().querySelector('.result.has-error'))).toBe('The program ran out of time after 10 seconds.');
    expect(dialog().querySelector('gr-table')).toBeNull();

    sbom.previewSampleLockFile.mockReturnValueOnce(throwError(() => new ApiError('Too many programs run. Try again.', 503)));
    await choose('', new File(['zlib 1.3'], 'other.lock'));
    expect(clean(dialog())).toContain('The program could not be testedToo many programs run. Try again.');
    sbom.previewSampleLockFile.mockReturnValueOnce(of(reply));
    await click(dialog(), 'Try Again');
    expect(clean(dialog())).toContain('60 packages found');

    await click(dialog(), 'Add');
    expect(sbom.createLockFileParser).toHaveBeenCalledExactlyOnceWith('acme', { name: 'acme-reader.wasm', file_pattern: 'acme.lock', pname: null, wasm: 'AGFzbQEAAAA=' });
  });

  it('forgets the sample file and stops the test when the dialog closes', async () => {
    const { page, sbom, dialog, clean, click, choose } = await show();
    const program = new File([new Uint8Array([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0])], 'acme-reader.wasm');
    const stopped = vi.fn();
    sbom.previewSampleLockFile.mockReturnValue(new Observable(() => stopped));
    await click(page, 'Add reader');
    await click(dialog(), 'Program');
    await choose('.wasm', program);
    await choose('', new File(['openssl 3.0.1'], 'acme.lock'));
    expect(clean(dialog())).toContain('Running the program');
    await click(dialog(), 'Add');
    expect(stopped).toHaveBeenCalledTimes(1);

    await click(page, 'Add reader');
    await click(dialog(), 'Program');
    await choose('.wasm', program);
    expect(clean(dialog())).toContain('Choose sample file');
    expect(sbom.previewSampleLockFile).toHaveBeenCalledTimes(1);
  });

  it('forgets the sample file of a saved program after the dialog closes', async () => {
    const saved = buildReader('r1', 'acme.lock', { name: 'acme-reader.wasm', is_wasm: true });
    const { sbom, dialog, clean, click, row, choose } = await show({ readers: [saved] });
    const program = new File([new Uint8Array([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0])], 'acme-reader.wasm');
    const testWithSample = async () => {
      await click(row('acme.lock'), 'Edit');
      await choose('.wasm', program);
    };
    await testWithSample();
    await choose('', new File(['openssl 3.0.1'], 'acme.lock'));
    expect(sbom.previewSampleLockFile).toHaveBeenCalledTimes(1);
    await click(dialog(), 'Cancel');
    await click(dialog(), 'Discard');
    await testWithSample();
    expect(clean(dialog())).toContain('Choose sample file');
    expect(sbom.previewSampleLockFile).toHaveBeenCalledTimes(1);
  });

  it('names the reason of a program that is not usable', async () => {
    const program = buildReader('r1', 'acme.lock', { name: 'acme-reader.wasm', is_wasm: true, compile_refusal_reason: 'The program takes too long to compile.' });
    const { clean, row } = await show({ readers: [program] });
    expect(clean(row('acme.lock'))).toContain('acme-reader.wasm · Not usable: The program takes too long to compile.');
  });

  it('replaces the program of a reader and keeps its other settings', async () => {
    const program = buildReader('r1', 'acme.lock', { name: 'acme-reader.wasm', is_wasm: true, pname: 'gateway' });
    const { sbom, dialog, clean, click, row, choose } = await show({ readers: [program] });
    expect(clean(row('acme.lock'))).toContain('acme-reader.wasm · Only in gateway');
    await click(row('acme.lock'), 'Edit');
    await choose('.wasm', new File([new Uint8Array([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0])], 'acme-reader-2.wasm'));
    await click(dialog(), 'Save');
    expect(sbom.updateLockFileParser).toHaveBeenCalledExactlyOnceWith('acme', 'r1', { name: 'acme-reader-2.wasm', wasm: 'AGFzbQEAAAA=' });
  });

  it.each([
    ['all compilers are busy', 'The server is already checking another program. Try again in 10 seconds.'],
    ['the compiler does not start', "The server couldn't start the compiler"],
  ])('shows the text of the server when %s', async (_case, text) => {
    const { page, sbom, dialog, clean, click, choose, button } = await show();
    const program = () => new File([new Uint8Array([0, 0x61, 0x73, 0x6d])], 'a.wasm');
    sbom.checkLockFileParser.mockReturnValueOnce(throwError(() => new ApiError(text, 503)));
    await click(page, 'Add reader');
    await click(dialog(), 'Program');
    await choose('.wasm', program());
    expect(clean(dialog().querySelector('.field-error'))).toBe(text);
    await choose('.wasm', program());
    sbom.createLockFileParser.mockReturnValueOnce(throwError(() => new ApiError(text, 503)));
    await click(dialog(), 'Add');
    expect(clean(dialog())).toContain(text);
    expect(button(dialog(), 'Add')).toBeDefined();
  });

  it('says that a program is unreadable instead of checking it forever', async () => {
    const { page, sbom, dialog, clean, click, choose } = await show();
    await click(page, 'Add reader');
    await click(dialog(), 'Program');
    const buildProgram = () => new File([new Uint8Array([0, 0x61, 0x73, 0x6d])], 'reader.wasm');
    const removed = buildProgram();
    vi.spyOn(removed, 'arrayBuffer').mockRejectedValueOnce(new DOMException('The file changed', 'NotReadableError'));
    await choose('.wasm', removed);
    expect(clean(dialog().querySelector('.field-error'))).toBe('Failed to read the file. Choose it again.');
    expect(clean(dialog())).not.toContain('The server checks the program');
    expect(sbom.checkLockFileParser).not.toHaveBeenCalled();
    await choose('.wasm', buildProgram());
    expect(sbom.checkLockFileParser).toHaveBeenCalledOnce();
    expect(dialog().querySelector('.field-error')).toBeNull();
  });

  it('guesses the columns again for another sample but keeps edited and saved columns', async () => {
    const { page, sbom, dialog, click, type, choose, row } = await show({ readers: [buildReader('r1', 'saved.lock', { settings: columns })] });
    const withComma = { separator: { text: ',' }, columns: ['name', 'version'] } as typeof columns;
    const answer = (guess: typeof columns) => of<LockFilePreview>({ lines: ['a 1'], packages: [], guess, package_count: 1, unread_lines: [], error: null });
    await click(page, 'Add reader');
    await choose('', new File(['openssl 3.0.1'], 'custom.lock'));
    sbom.previewSampleLockFile.mockImplementation(() => answer(withComma));
    await choose('', new File(['openssl,3.0.1'], 'other.lock'));
    expect(sbom.previewSampleLockFile).toHaveBeenLastCalledWith('acme', expect.objectContaining({ name: 'other.lock' }), undefined);
    await type('comment-prefixes', '#');
    await choose('', new File(['zlib,1'], 'third.lock'));
    const edited = { ...withComma, comment_prefixes: ['#'] };
    expect(sbom.previewSampleLockFile).toHaveBeenLastCalledWith('acme', expect.objectContaining({ name: 'third.lock' }), edited);
    await click(dialog(), 'Add');
    expect(sbom.createLockFileParser).toHaveBeenCalledExactlyOnceWith('acme', expect.objectContaining({ settings: edited }));

    await click(row('saved.lock'), 'Edit');
    await choose('', new File(['a,1'], 'saved.lock'));
    await choose('', new File(['b,1'], 'saved-2.lock'));
    expect(sbom.previewSampleLockFile).toHaveBeenLastCalledWith('acme', expect.objectContaining({ name: 'saved-2.lock' }), columns);
  });

  it('changes from columns without versions to a program and focuses Choose program', async () => {
    const { page, sbom, dialog, click, choose, button } = await show();
    sbom.previewSampleLockFile.mockImplementation(() => of<LockFilePreview>({ lines: ['openssl'], packages: [], guess: { separator: 'whitespace', columns: ['name'], without_versions: true }, package_count: 1, unread_lines: [], error: null }));
    await click(page, 'Add reader');
    await choose('', new File(['openssl'], 'custom.lock'));
    await click(dialog(), 'Use a program');
    expect(button(dialog(), 'Program')!.ariaPressed ?? button(dialog(), 'Program')!.ariaChecked).toBe('true');
    expect(document.activeElement).toBe(button(dialog(), 'Choose program'));
    expect((document.getElementById('reader-file-pattern') as HTMLInputElement).value).toBe('custom.lock');
  });

  it('cuts the name of a reader for a long file name to the 200 characters of the server', async () => {
    const { page, sbom, dialog, click, type } = await show();
    await click(page, 'Add reader');
    await type('reader-file-pattern', `${'ä'.repeat(240)}.lock`);
    await click(dialog(), 'Ask each time');
    await click(dialog(), 'Add');
    expect(sbom.createLockFileParser).toHaveBeenCalledExactlyOnceWith('acme', { name: 'ä'.repeat(200), file_pattern: `${'ä'.repeat(240)}.lock`, pname: null });
  });

  it.each([['Add reader', 'reader-file-pattern'], ['Add pattern', 'file-pattern']])('refuses . and .. as file name in "%s"', async (label, id) => {
    const { page, dialog, clean, click, type } = await show();
    await click(page, label);
    for (const name of ['.', '..']) {
      await type(id, name);
      expect(clean(dialog())).toContain('Enter a file name without folders, such as custom.lock or *.lock');
    }
    await type(id, '...');
    expect(clean(dialog())).not.toContain('Enter a file name without folders');
  });

  it('explains what the deletion of a file name pattern changes', async () => {
    const { row, click, requests } = await show({ patterns: [{ file_pattern: '*.own', executable: true, archive: false, managed: false }] });
    await click(row('*.own'), 'Delete');
    expect(requests[0].consequence).toBe("Later SBOMs use the server's detection result for files with this name again: executable, archive, or neither. Already published SBOMs stay the same.");
  });

  it('shows why the server refuses a program beside the field and keeps the rest', async () => {
    const { page, sbom, dialog, clean, click, type, choose, button } = await show();
    sbom.checkLockFileParser.mockReturnValueOnce(throwError(() => new ApiError('The program needs an exported function named parse', 400)));
    await click(page, 'Add reader');
    await type('reader-file-pattern', 'mine.lock');
    await click(dialog(), 'Program');
    await choose('.wasm', new File([new Uint8Array([0, 0x61, 0x73, 0x6d])], 'a.wasm'));
    expect(clean(dialog().querySelector('.field-error'))).toBe('The program needs an exported function named parse');
    expect(field('reader-file-pattern').value).toBe('mine.lock');
    button(dialog(), 'Add')!.click();
    expect(sbom.createLockFileParser).not.toHaveBeenCalled();
  });

  it('a file name alone asks in each release', async () => {
    const { page, sbom, dialog, clean, click, type, row } = await show({ readers: [buildReader(null, 'Cargo.lock', { name: 'Cargo', built_in: true, is_wasm: true })] });
    await click(page, 'Add reader');
    await type('reader-file-pattern', 'vendor/list.txt');
    expect(clean(dialog())).toContain('Enter a file name without folders, such as custom.lock or *.lock');
    await type('reader-file-pattern', 'list.txt');
    await click(dialog(), 'Ask each time');
    await click(dialog(), 'Add');
    expect(sbom.createLockFileParser).toHaveBeenCalledExactlyOnceWith('acme', { name: 'list.txt', file_pattern: 'list.txt', pname: null });
    expect(clean(row('list.txt'))).toContain('Asked in each release');
    expect(clean(page.querySelector('details'))).toContain('Cargo.lock');
  });

  it('adds the pattern *.xyz as executable and *.ts as neither', async () => {
    const { page, sbom, dialog, clean, click, type, row, select } = await show();
    await click(page, 'Add pattern');
    await type('file-pattern', '*.xyz');
    await click(dialog(), 'Add');
    expect(sbom.createFilePattern).toHaveBeenLastCalledWith('acme', { file_pattern: '*.xyz', executable: true, archive: false });
    expect(clean(row('*.xyz'))).toContain('Executable');
    await click(page, 'Add pattern');
    await type('file-pattern', '*.ts');
    await select(dialog(), 'file-kind', 'Neither');
    await click(dialog(), 'Add');
    expect(sbom.createFilePattern).toHaveBeenLastCalledWith('acme', { file_pattern: '*.ts', executable: false, archive: false });
    expect(clean(row('*.ts'))).toContain('Neither');
    await click(row('*.ts'), 'Edit');
    expect(field('file-pattern').disabled).toBe(true);
    await select(dialog(), 'file-kind', 'Archive');
    await click(dialog(), 'Save');
    expect(sbom.updateFilePattern).toHaveBeenCalledExactlyOnceWith('acme', '*.ts', { executable: false, archive: true });
  });

  it('managed rows are read-only, others can be changed', async () => {
    const { page, row, button, click, dialog, clean } = await show({
      manufacturer: { managed: true },
      licenses: [buildLicense('server', { managed: true }), buildLicense('own')],
      readers: [buildReader('r1', 'server.lock', { managed: true }), buildReader('r2', 'own.lock')],
      patterns: [{ file_pattern: '*.srv', executable: true, archive: false, managed: true }, { file_pattern: '*.own', executable: true, archive: false, managed: false }],
    });
    expect(field('sbom-company').disabled).toBe(true);
    expect(button(page, 'Save Changes')).toBeUndefined();
    for (const name of ['server license', 'server.lock', '*.srv']) {
      expect(button(row(name), 'Edit')).toBeUndefined();
      expect(button(row(name), 'Delete')).toBeUndefined();
      expect(button(row(name), "Set in the server's configuration file")).toBeDefined();
    }
    for (const name of ['own license', 'own.lock', '*.own']) expect(button(row(name), 'Edit')).toBeDefined();
    await click(row('server license'), 'View');
    expect(field('own-license-text').value).toBe('Text of server');
    expect(clean(dialog().querySelector('.gr-dialog__footer'))).toBe('Close');
  });

  it('with only editProducts everything but the signing cache can be changed and the other way round', async () => {
    const editor = await show({ permissions: ['viewProject', 'editProducts'], manufacturer: { signing_cache: 'main' } });
    expect(editor.getSubscribedCaches).not.toHaveBeenCalled();
    expect(field('sbom-company').disabled).toBe(false);
    expect(field('sbom-signing-cache').disabled).toBe(true);
    expect(editor.clean(field('sbom-signing-cache'))).toContain('main');
    TestBed.resetTestingModule();
    const admin = await show({ permissions: ['viewProject', 'manageProjectSettings'], licenses: [buildLicense('own')] });
    expect(field('sbom-company').disabled).toBe(true);
    expect(field('sbom-signing-cache').disabled).toBe(false);
    expect(admin.button(admin.page, 'Add license')).toBeUndefined();
    await admin.select(admin.page, 'sbom-signing-cache', 'main cache');
    await admin.click(admin.page, 'Save Changes');
    expect(admin.sbom.saveManufacturer).toHaveBeenCalledExactlyOnceWith('acme', { signing_cache: 'main' });
    TestBed.resetTestingModule();
    const viewer = await show({ permissions: ['viewProject'], licenses: [buildLicense('own')] });
    expect(viewer.clean(viewer.page.querySelector('app-settings-access-state-badge'))).toContain('Read-only');
    for (const label of ['Save Changes', 'Add license', 'Add reader', 'Add pattern', 'Edit', 'Delete']) expect(viewer.button(viewer.page, label)).toBeUndefined();
  });

  it('shows that it loads instead of a blank page before the first answer', async () => {
    const context = setup();
    context.sbom.getCustomLicenses.mockReturnValueOnce(NEVER);
    await context.settle();
    expect(context.clean(context.page)).toContain('Loading SBOM settings');
  });

  it('shows one error with Retry when loading fails', async () => {
    const context = setup();
    context.sbom.getCustomLicenses.mockReturnValueOnce(throwError(() => new ApiError('Busy', 503)));
    await context.settle();
    expect(context.clean(context.page)).toContain('Failed to load the SBOM settings');
    await context.click(context.page, 'Try Again');
    expect(field('sbom-company').value).toBe('Acme GmbH');
  });
});
