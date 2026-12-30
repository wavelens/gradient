/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { firstValueFrom, of, throwError } from 'rxjs';
import type { ProjectLockFileParser, OpenQuestion } from '@core/models';
import { ApiError } from '@core/services/api.service';
import type { SbomApiService } from '@core/services/sbom-api.service';
import { buildChangeSender } from '../release-sbom-page/release-sbom-page-actions.testing';
import { buildOpenQuestion, buildSaveAnswersReply, buildSbomPage } from '../release-sbom-page/sbom-page.testing';
import { QuestionDraft, createInitialValuesFromFirstSuggestion } from './question-draft';
import { AnswerSubmissionInput, findLockFileReaderForFileName, submitQuestionAnswer } from './submit-question-answer';

const reply = buildSaveAnswersReply();
const lockFile = buildOpenQuestion({ package: 'gateway@2.4.0', kind: { type: 'unknown_lock_file' }, field: 'contents', question: 'lock-file:deps/custom.lock', file: 'deps/custom.lock' });
const columns = { separator: 'whitespace' as const, columns: ['name' as const, 'version' as const] };

function setup(fields: Partial<AnswerSubmissionInput> = {}) {
  const api = {
    saveAnswers: vi.fn(() => of(reply)),
    undoAnswers: vi.fn(() => of(reply)),
    uploadContents: vi.fn(() => of(reply)),
    saveManufacturer: vi.fn((_project: string, changes: object) => of({ managed: false, ...changes })),
    createCustomLicense: vi.fn((_project: string, license: object) => of({ id: 'l1', managed: false, ...license })),
    createLockFileParser: vi.fn((_project: string, reader: object) => of({ id: 'p1', managed: false, ...reader })),
    updateLockFileParser: vi.fn((_project: string, id: string, changes: object) => of({ id, managed: false, ...changes })),
    deleteLockFileParser: vi.fn(() => of({ deleted: true })),
  };
  const input: AnswerSubmissionInput = {
    api: api as unknown as SbomApiService,
    sbomChangeSender: buildChangeSender(api),
    project: 'acme',
    packageName: 'gateway',
    manufacturer: { name: 'Acme GmbH', managed: false },
    readers: [],
    onLicenseCreated: vi.fn(),
    onManufacturerSaved: vi.fn(),
    ...fields,
  };
  const submit = (question: OpenQuestion, changes: Partial<QuestionDraft>) =>
    firstValueFrom(submitQuestionAnswer(input, question, { ...createInitialValuesFromFirstSuggestion(question), ...changes }));
  return { api, input, submit };
}

describe('submitQuestionAnswer', () => {
  it('saves an answer for the shown page and undoes it for the newest one', async () => {
    const { api, input, submit } = setup();
    const sent = await submit(buildOpenQuestion(), { choice: 'license', license: 'MIT', otherReleases: ['r0'] });
    expect(api.saveAnswers).toHaveBeenCalledWith('r1', {
      answers: [{ package: 'ring@0.17.8', field: 'license', question: null, value: 'MIT' }], other_release_ids: ['r0'], evaluation: 'e1', change_key: 'k1',
    });
    expect(sent.savedText).toBe('MIT');
    input.sbomChangeSender.storeLoadedPage(buildSbomPage({ evaluation: 'e2', change_key: 'k5' }));
    await firstValueFrom(sent.undo!());
    expect(api.undoAnswers).toHaveBeenCalledWith('r1', 'g1', { evaluation: 'e2', change_key: 'k5' });
  });

  it('names the typed packages', async () => {
    const { submit } = setup();
    const packages = [{ name: 'serialport', version: '4.6.1' }, { name: '', version: '' }];
    expect((await submit(lockFile, { choice: 'packages', packages })).savedText).toBe('serialport 4.6.1');
  });

  it('keeps the short message short for a suggestion with many packages', async () => {
    const { submit } = setup();
    const packages = ['a', 'b', 'c', 'd', 'e'].map((name) => ({ name, version: '1' }));
    const question = { ...lockFile, suggestions: [{ value: JSON.stringify({ packages }), found_in: 'earlier answer', invalid_spdx_expression: false }] };
    expect((await submit(question, {})).savedText).toBe('a 1, b 1, c 1 and 2 more');
  });

  it('names the ticked libraries', async () => {
    const { submit } = setup();
    const question = buildOpenQuestion({ kind: { type: 'static_libraries_linked', libraries: ['zlib', 'openssl'], unreadable_libraries: [] }, field: 'contents', question: 'libraries' });
    expect((await submit(question, { choice: 'libraries', checkedLibraryNames: ['openssl', 'zlib'] })).savedText).toBe('openssl and zlib');
    expect((await submit(question, { choice: 'libraries', checkedLibraryNames: ['openssl'] })).savedText).toBe('openssl');
    expect((await submit(question, { choice: 'no_libraries' })).savedText).toBe('None of these');
  });

  it('creates an own license from name and text and selects it, asks for the company name when it is empty', async () => {
    const { api, input, submit } = setup({ manufacturer: { name: null, managed: false } });
    const sent = await submit(buildOpenQuestion(), { choice: 'own_license', licenseName: 'Firmware (v1)', licenseText: 'All rights reserved', company: 'Müller & Söhne' });
    expect(sent.savedText).toBe('Firmware (v1)');
    expect(api.saveManufacturer).toHaveBeenCalledWith('acme', { name: 'Müller & Söhne' });
    expect(api.createCustomLicense).toHaveBeenCalledWith('acme', { license_ref: 'LicenseRef-Muller-Sohne-Firmware-v1', name: 'Firmware (v1)', text: 'All rights reserved' });
    expect(input.onLicenseCreated).toHaveBeenCalledWith(expect.objectContaining({ license_ref: 'LicenseRef-Muller-Sohne-Firmware-v1' }));
    expect(api.saveAnswers).toHaveBeenCalledWith('r1', expect.objectContaining({ answers: [expect.objectContaining({ value: 'LicenseRef-Muller-Sohne-Firmware-v1' })] }));
  });

  it('keeps the created license when the answer fails', async () => {
    const { api, input, submit } = setup();
    api.saveAnswers.mockReturnValue(throwError(() => new Error('offline')));
    await expect(submit(buildOpenQuestion(), { choice: 'own_license', licenseName: 'Firmware', licenseText: 'x' })).rejects.toThrow('offline');
    expect(input.onLicenseCreated).toHaveBeenCalledTimes(1);
  });

  it('uploads a reader, an SBOM', async () => {
    const { api, submit } = setup();
    const sbom = new File(['{}'], 'supplier.cdx.json');
    await submit(lockFile, { choice: 'upload_sbom', file: sbom });
    expect(api.uploadContents).toHaveBeenCalledWith('r1', { file: sbom, package: 'gateway@2.4.0', question: 'lock-file:deps/custom.lock', evaluation: 'e1', change_key: 'k1' });
    await submit(lockFile, { choice: 'upload_reader', file: new File(['\0asm'], 'reader.wasm'), filePattern: 'custom.lock' });
    expect(api.createLockFileParser).toHaveBeenCalledWith('acme', { name: 'reader.wasm', file_pattern: 'custom.lock', pname: null, wasm: btoa('\0asm') });
  });

  it('saves the columns as a new reader, only in one package or as a change of the reader', async () => {
    const reader: ProjectLockFileParser = { id: 'p7', name: 'Acme columns', file_pattern: 'custom.lock', settings: { ...columns, columns: ['name'] }, managed: false, is_wasm: false, built_in: false };
    const { api, submit } = setup({ readers: [reader] });
    const sent = await submit(lockFile, { choice: 'choose_columns', columns, filePattern: 'custom.lock', onlyInPackage: true });
    expect(api.createLockFileParser).toHaveBeenCalledWith('acme', { name: 'Columns of custom.lock', file_pattern: 'custom.lock', pname: 'gateway', settings: columns });
    expect(sent.reply).toBeNull();
    await firstValueFrom(sent.undo!());
    expect(api.deleteLockFileParser).toHaveBeenCalledWith('acme', 'p1');
    const changed = await submit(lockFile, { choice: 'choose_columns', columns, filePattern: 'custom.lock', changedReader: 'p7' });
    expect(api.updateLockFileParser).toHaveBeenLastCalledWith('acme', 'p7', { settings: columns });
    await firstValueFrom(changed.undo!());
    expect(api.updateLockFileParser).toHaveBeenLastCalledWith('acme', 'p7', { settings: reader.settings });
  });

  it('refuses a file that is no program before the upload', async () => {
    const { api, submit } = setup();
    await expect(submit(lockFile, { choice: 'upload_reader', file: new File(['PK'], 'reader.wasm'), filePattern: 'custom.lock' })).rejects.toThrow('This is not a WebAssembly program.');
    expect(api.createLockFileParser).not.toHaveBeenCalled();
  });

  it.each([0, 502])('takes a reader that is gone after a reply lost with status %i as undone', async (status) => {
    const { api, submit } = setup();
    const sent = await submit(lockFile, { choice: 'choose_columns', columns, filePattern: 'custom.lock' });
    const gone = () => throwError(() => new ApiError('This item is already gone.', 404));
    api.deleteLockFileParser.mockImplementationOnce(gone);
    await expect(firstValueFrom(sent.undo!())).rejects.toThrow('already gone');
    api.deleteLockFileParser.mockReturnValueOnce(throwError(() => new ApiError('Offline', status))).mockImplementationOnce(gone);
    await expect(firstValueFrom(sent.undo!())).rejects.toThrow('Offline');
    expect(await firstValueFrom(sent.undo!())).toBeNull();
  });

  it('saves the manufacturer and undoes it', async () => {
    const { api, input, submit } = setup({ manufacturer: { name: null, contact: null, managed: false } });
    const question = buildOpenQuestion({ package: 'product', kind: { type: 'manufacturer' }, field: 'creator' });
    const sent = await submit(question, { choice: 'manufacturer', company: 'Acme GmbH', contact: 'info@acme.example', securityContact: '' });
    expect(api.saveManufacturer).toHaveBeenCalledWith('acme', { name: 'Acme GmbH', contact: 'info@acme.example' });
    expect(input.onManufacturerSaved).toHaveBeenCalled();
    await firstValueFrom(sent.undo!());
    expect(api.saveManufacturer).toHaveBeenLastCalledWith('acme', { name: null, contact: null });
  });
});

describe('findLockFileReaderForFileName', () => {
  const reader = (fields: Partial<ProjectLockFileParser>): ProjectLockFileParser => ({ id: 'p1', name: 'Acme columns', file_pattern: 'custom.lock', managed: false, is_wasm: false, built_in: false, ...fields });

  it('finds readers of the same name, also those of this package only', () => {
    expect(findLockFileReaderForFileName([reader({})], 'Custom.lock', 'gateway')?.name).toBe('Acme columns');
    expect(findLockFileReaderForFileName([reader({ pname: 'other' })], 'custom.lock', 'gateway')).toBeUndefined();
    expect(findLockFileReaderForFileName([reader({}), reader({ id: 'p2', pname: 'gateway' })], 'custom.lock', 'gateway')?.id).toBe('p2');
  });
});
