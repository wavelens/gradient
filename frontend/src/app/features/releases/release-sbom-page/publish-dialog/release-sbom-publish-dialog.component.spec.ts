/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { NEVER, Observable, defer, of, throwError } from 'rxjs';
import type { ManufacturerRequest, ManufacturerResponse, ProductResponse, PublishSbomRequest, PublishedSbom, ReleaseSummary, SbomComparisonReply } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { buildProduct, buildReleaseSummary } from '@shared/releases/release.testing';
import { buildAnswerContext, releaseSbomPageTestActions } from '../release-sbom-page-actions.testing';
import { buildPublishedSbomVersion, buildSbomPage } from '../sbom-page.testing';
import { ReleaseSbomPublishDialog } from './release-sbom-publish-dialog.component';

const { clean, dialog, fieldOf, find, press, removeDialogs, settle, type } = releaseSbomPageTestActions;
const published = { document_version: 1, published_at: '2026-12-12T10:00:00', open_questions: 0 };
const acme: ManufacturerResponse = { name: 'Acme GmbH', contact: 'https://acme.example', signing_cache: 'acme-releases', managed: false };
const nobody: ManufacturerResponse = { managed: false };
const gaps = { state: { type: 'ready', open_questions: 3, open_questions_can_change: false, all_packages_known: true } } satisfies Partial<ReleaseSummary>;
const warning = 'Published SBOMs cannot be deleted and the version can no longer be changed.';

const comparedWith: SbomComparisonReply = {
  compared_with: { version: '2.3.0', document_version: 4 },
  changes: { added: [{ name: 'zstd', version: '1.5.6' }], added_count: 131, removed: [], removed_count: 3, changed: [], changed_count: 12, packages_by_change: [{ field: 'cpe', change: 'added', count: 12 }], license_texts_changed: false },
};

interface Shown {
  comparison?: () => Observable<SbomComparisonReply>;
  release?: Partial<ReleaseSummary>;
  product?: Partial<ProductResponse>;
  manufacturer?: ManufacturerResponse;
  canChooseCache?: boolean;
  unreadLockFiles?: string[];
}

async function show({ release = {}, product = {}, manufacturer = acme, canChooseCache = false, unreadLockFiles = [], comparison = () => of({ compared_with: null, changes: null }) }: Shown = {}) {
  const api = {
    getManufacturer: vi.fn(() => of(manufacturer)),
    saveManufacturer: vi.fn((_project: string, request: ManufacturerRequest): Observable<ManufacturerResponse> => of({ ...request, managed: false })),
    publishReleaseSbom: vi.fn((_release: string, _request: PublishSbomRequest): Observable<PublishedSbom> => of(buildPublishedSbomVersion())),
    listPublishedSbomVersions: vi.fn((): Observable<PublishedSbom[]> => of([])),
    getSbomDiff: vi.fn((_release: string) => comparison()),
  };
  TestBed.configureTestingModule({ imports: [ReleaseSbomPublishDialog], providers: [provideRouter([]), { provide: SbomApiService, useValue: api }] });
  const fixture = TestBed.createComponent(ReleaseSbomPublishDialog);
  const context = buildAnswerContext({ manufacturer }, api);
  const shown = buildReleaseSummary(release);
  const inputs = { context, product: buildProduct(product), release: shown, packageCount: 230, gitHostName: 'GitHub', canChooseCache, unreadLockFiles };
  for (const [name, value] of Object.entries(inputs)) fixture.componentRef.setInput(name, value);
  const events = { published: vi.fn(), createRelease: vi.fn(), showRowPackages: vi.fn() };
  fixture.componentInstance.published.subscribe(events.published);
  fixture.componentInstance.createRelease.subscribe(events.createRelease);
  fixture.componentInstance.showRowPackages.subscribe(events.showRowPackages);
  await settle(fixture);
  return { fixture, api, context, events, host: fixture.nativeElement as HTMLElement };
}

const isOff = (button: HTMLButtonElement | undefined) => button?.getAttribute('aria-disabled') === 'true' || button?.disabled;
const reasonOf = (root: ParentNode, button: HTMLButtonElement) => clean(root.querySelector(`[id="${button.getAttribute('aria-describedby')}"]`)) || button.parentElement?.querySelector('.sr-only, [hidden]')?.textContent?.trim();

describe('ReleaseSbomPublishDialog', () => {
  afterEach(removeDialogs);

  it('names what gets public, the first Publish says that it cannot be deleted', async () => {
    const { fixture, host, api, events } = await show({ product: { public_page: true } });
    await press(fixture, host, 'Publish');
    const text = clean(dialog());
    for (const part of ['gateway 2.4.0', 'CycloneDX and SPDX, 230 packages', 'Acme GmbH, https://acme.example', 'Signed by acme-releases', 'Anyone with the link can download the files', 'Will be attached to release v2.4.0 if it exists', warning]) {
      expect(text).toContain(part);
    }
    await press(fixture, dialog()!, 'Publish');
    expect(api.publishReleaseSbom).toHaveBeenCalledExactlyOnceWith('r1', { reason: null, commit: '3f9c1aa', evaluation: 'e1', change_key: 'k1' });
    expect(events.published).toHaveBeenCalledTimes(1);
    expect(dialog()).toBeNull();
  });

  it('Publish update after a change, the status Published otherwise', async () => {
    const { fixture, host } = await show({ release: { published, changed_since_published: true } });
    await press(fixture, host, 'Publish update');
    expect(clean(dialog())).toContain('SBOM 2');
    expect(clean(dialog())).not.toContain(warning);
    removeDialogs();
    fixture.componentRef.setInput('release', buildReleaseSummary({ published }));
    await settle(fixture);
    expect(clean(host.querySelector('gr-status-badge'))).toBe('Published');
    expect(host.querySelector('button')).toBeNull();
  });

  it.each([
    ['open questions that need only a reason', { release: gaps }, true],
    ['open questions that the product forbids', { release: gaps, product: { publish_only_when_complete: true } }, false],
    ['packages that are still read', { release: { state: { type: 'reading', done: 1, total: 3 } } }, false],
  ] as [string, Shown, boolean][])('is filled only when publishing is possible: %s', async (_name, shown, isFilled) => {
    const { host } = await show(shown);
    expect(host.querySelector('button')!.classList.contains('gr-button--secondary')).toBe(!isFilled);
  });

  it('is off while reading and names the reason', async () => {
    const { host } = await show({ release: { state: { type: 'reading', done: 1, total: 3 } } });
    const button = host.querySelector('button')!;
    expect(isOff(button)).toBe(true);
    expect(reasonOf(document, button)).toBe('Packages still load.');
  });

  describe('with a lock file that is not read yet', () => {
    const unreadText = "The server hasn't read this lock file yet: src/Cargo.lock. Packages can be missing until then.";
    const refusal = "The server hasn't read these lock files yet: src/Cargo.lock. Their packages don't appear in the release.";

    it.each<[string, Partial<ReleaseSummary>]>([['Publish', {}], ['Publish update', { published }]])('%s is off and names the file', async (label, release) => {
      const { host } = await show({ release, unreadLockFiles: ['src/Cargo.lock'] });
      const button = find(host, label)!;
      expect(isOff(button)).toBe(true);
      expect(reasonOf(document, button)).toBe(unreadText);
    });

    it('the open dialog names the file, keeps the typed reason and can publish after the file was read', async () => {
      const { fixture, host } = await show({ release: gaps });
      await press(fixture, host, 'Publish');
      await type(fixture, fieldOf(dialog()!, 'Reason for the missing data'), 'Supplier');
      fixture.componentRef.setInput('unreadLockFiles', ['src/Cargo.lock']);
      await settle(fixture);
      expect(clean(dialog()!.querySelector('[role=alert]'))).toContain(unreadText);
      expect(isOff(find(dialog()!, 'Publish'))).toBe(true);
      fixture.componentRef.setInput('unreadLockFiles', []);
      await settle(fixture);
      expect(clean(dialog())).not.toContain('src/Cargo.lock');
      expect(fieldOf(dialog()!, 'Reason for the missing data')!.value).toBe('Supplier');
      expect(isOff(find(dialog()!, 'Publish'))).toBe(false);
    });

    it('a refusal names the file once and nothing stays after the file was read', async () => {
      const { fixture, host, api, events } = await show();
      api.publishReleaseSbom.mockReturnValueOnce(throwError(() => new ApiError(refusal, 409, 'lock_files_not_read')));
      await press(fixture, host, 'Publish');
      await press(fixture, dialog()!, 'Publish');
      expect(clean(dialog())).toContain(refusal);
      fixture.componentRef.setInput('unreadLockFiles', ['src/Cargo.lock']);
      await settle(fixture);
      expect(clean(dialog())).toContain(unreadText);
      expect(clean(dialog())).not.toContain(refusal);
      fixture.componentRef.setInput('unreadLockFiles', []);
      await settle(fixture);
      expect(clean(dialog())).not.toContain('src/Cargo.lock');
      await press(fixture, dialog()!, 'Publish');
      expect(events.published).toHaveBeenCalledTimes(1);
    });
  });

  it('names the build and publishes a newer build only after it was shown', async () => {
    const { fixture, host, api, context } = await show({ release: gaps });
    const markAsShown = vi.spyOn(context.changeSender, 'markNewestPublishableStateAsShown');
    await press(fixture, host, 'Publish');
    expect(clean(dialog())).toContain('Build v2.4.0, 3f9c1aa');
    await type(fixture, fieldOf(dialog()!, 'Reason for the missing data'), 'Supplier');
    fixture.componentRef.setInput('release', buildReleaseSummary({ evaluation: 'e2', commit: '77aa001', state: { type: 'ready', open_questions: 5, open_questions_can_change: false, all_packages_known: true } }));
    fixture.componentRef.setInput('packageCount', 231);
    await settle(fixture);
    for (const part of ['Build v2.4.0, 3f9c1aa', '230 packages', '3 open questions', 'A newer build replaced this one.']) expect(clean(dialog())).toContain(part);
    expect(find(dialog()!, 'Publish')).toBeUndefined();
    markAsShown.mockClear();
    await press(fixture, dialog()!, 'Show new build');
    expect(api.publishReleaseSbom).not.toHaveBeenCalled();
    expect(markAsShown).toHaveBeenCalledTimes(1);
    for (const part of ['Build v2.4.0, 77aa001', '231 packages', '5 open questions']) expect(clean(dialog())).toContain(part);
    expect(clean(dialog())).not.toContain('A newer build replaced this one.');
    expect(fieldOf(dialog()!, 'Reason for the missing data')!.value).toBe('Supplier');
    await press(fixture, dialog()!, 'Publish');
    expect(api.publishReleaseSbom).toHaveBeenCalledExactlyOnceWith('r1', expect.objectContaining({ commit: '77aa001', reason: 'Supplier' }));
  });

  describe('changes since the last published SBOM', () => {
    const changes = () => dialog()!.querySelector<HTMLElement>('.changes')!;

    it('counts the changes since the previous release and lists the packages', async () => {
      const { fixture, host, api } = await show({ comparison: () => of(comparedWith) });
      expect(api.getSbomDiff).not.toHaveBeenCalled();
      await press(fixture, host, 'Publish');
      expect(api.getSbomDiff).toHaveBeenCalledExactlyOnceWith('r1');
      expect(clean(changes().querySelector('summary'))).toBe('Changes since 2.3.0: 131 added, 3 removed, 12 changed');
      expect(clean(changes().querySelector('app-published-version-changes'))).toContain('zstd 1.5.6');
    });

    it('an update names the SBOM of the same release, changes without packages have no list', async () => {
      const changed = { ...comparedWith.changes!, added: [], added_count: 0, removed_count: 0, changed_count: 0, packages_by_change: [], license_texts_changed: true };
      const { fixture, host } = await show({
        release: { published, changed_since_published: true }, comparison: () => of({ compared_with: { version: '2.4.0', document_version: 1 }, changes: changed }),
      });
      await press(fixture, host, 'Publish update');
      expect(clean(changes())).toBe('Changes since SBOM 1: License texts');
      expect(changes().querySelector('details')).toBeNull();
    });

    it('nothing was published before: no text', async () => {
      const { fixture, host } = await show();
      await press(fixture, host, 'Publish');
      expect(clean(changes())).toBe('');
    });

    it('can publish while the comparison loads', async () => {
      const { fixture, host, api } = await show({ comparison: () => NEVER });
      await press(fixture, host, 'Publish');
      expect(clean(changes())).toBe('Comparing with the last published SBOM');
      await press(fixture, dialog()!, 'Publish');
      expect(api.publishReleaseSbom).toHaveBeenCalledTimes(1);
    });

    it('a failed comparison can be tried again and does not stop publishing', async () => {
      let fails = true;
      const { fixture, host, api } = await show({ comparison: () => (fails ? throwError(() => new ApiError('busy', 503)) : of(comparedWith)) });
      await press(fixture, host, 'Publish');
      expect(clean(changes())).toContain('Failed to compare with the last published SBOM');
      expect(isOff(find(dialog()!, 'Publish'))).toBeFalsy();
      fails = false;
      await press(fixture, dialog()!, 'Try again');
      expect(clean(changes())).toContain('Changes since 2.3.0');
      await press(fixture, dialog()!, 'Publish');
      expect(api.publishReleaseSbom).toHaveBeenCalledTimes(1);
    });

    it('shows the new counts after a change of another person', async () => {
      let added = 131;
      const { fixture, host, api } = await show({ comparison: () => of({ ...comparedWith, changes: { ...comparedWith.changes!, added_count: added } }) });
      api.publishReleaseSbom.mockReturnValueOnce(throwError(() => new ApiError('The release was changed meanwhile.', 409, 'release_changed_meanwhile')));
      await press(fixture, host, 'Publish');
      expect(clean(changes())).toContain('131');
      added = 130;
      await press(fixture, dialog()!, 'Publish');
      expect(clean(changes())).toContain('130');
      expect(clean(changes())).not.toContain('131');
    });

    it('is loaded again for a newer build', async () => {
      const { fixture, host, api } = await show({ comparison: () => of(comparedWith) });
      await press(fixture, host, 'Publish');
      fixture.componentRef.setInput('release', buildReleaseSummary({ evaluation: 'e2' }));
      await settle(fixture);
      expect(api.getSbomDiff).toHaveBeenCalledTimes(1);
      await press(fixture, dialog()!, 'Show new build');
      expect(api.getSbomDiff).toHaveBeenCalledTimes(2);
    });
  });

  it('asks for a reason with 3 open questions', async () => {
    const { fixture, host, api } = await show({ release: gaps });
    await press(fixture, host, 'Publish');
    expect(clean(dialog())).toContain('3 open questions');
    expect(isOff(find(dialog()!, 'Publish'))).toBe(true);
    await type(fixture, fieldOf(dialog()!, 'Reason for the missing data'), ' Firmware of a supplier ');
    await press(fixture, dialog()!, 'Publish');
    expect(api.publishReleaseSbom).toHaveBeenCalledExactlyOnceWith('r1', { reason: 'Firmware of a supplier', commit: '3f9c1aa', evaluation: 'e1', change_key: 'k1' });
  });

  describe('no open question, but a store path without a known package', () => {
    const missing = 'At least one store path of this release has no known package';
    const state = { type: 'ready', open_questions: 0, open_questions_can_change: false, all_packages_known: false } as const;

    it.each([false, true])('asks for a reason and sends it, lock file reader timed out: %s', async (open_questions_can_change) => {
      const { fixture, host, api } = await show({ release: { state: { ...state, open_questions_can_change, has_unread_lock_files: false } } });
      await press(fixture, host, 'Publish');
      expect(clean(dialog())).toContain(`Missing ${missing}`);
      expect(isOff(find(dialog()!, 'Publish'))).toBe(true);
      await type(fixture, fieldOf(dialog()!, 'Reason for the missing data'), ' Firmware of a supplier ');
      await press(fixture, dialog()!, 'Publish');
      expect(api.publishReleaseSbom).toHaveBeenCalledExactlyOnceWith('r1', expect.objectContaining({ reason: 'Firmware of a supplier' }));
    });

    it('cannot be published when the product forbids gaps', async () => {
      const { fixture, host } = await show({ release: { state }, product: { publish_only_when_complete: true } });
      await press(fixture, host, 'Publish');
      expect(clean(dialog())).toContain(`This product can publish only complete SBOMs. ${missing}.`);
      expect(find(dialog()!, 'Publish')).toBeUndefined();
    });

    it('a newer build changes it only after it was shown', async () => {
      const { fixture, host } = await show();
      await press(fixture, host, 'Publish');
      fixture.componentRef.setInput('release', buildReleaseSummary({ evaluation: 'e2', commit: '77aa001', state }));
      await settle(fixture);
      expect(clean(dialog())).not.toContain(missing);
      await press(fixture, dialog()!, 'Show new build');
      expect(clean(dialog())).toContain(missing);
    });
  });

  it('Show packages is hidden after a newer build replaced the shown one', async () => {
    const { fixture, host } = await show();
    fixture.componentRef.setInput('noCpeOrRegistryAddressPackageCount', 12);
    await press(fixture, host, 'Publish');
    expect(find(dialog()!, 'Show packages')).toBeDefined();
    fixture.componentRef.setInput('release', buildReleaseSummary({ evaluation: 'e2', commit: '77aa001' }));
    await settle(fixture);
    expect(clean(dialog())).toContain('CPE or registry Missing for 12 packages');
    expect(find(dialog()!, 'Show packages')).toBeUndefined();
    await press(fixture, dialog()!, 'Show new build');
    expect(find(dialog()!, 'Show packages')).toBeDefined();
  });

  it('Show packages closes the dialog and asks for the packages of its row, a typed reason is not lost without a question', async () => {
    const { fixture, host, events } = await show({ release: gaps });
    fixture.componentRef.setInput('noCpeOrRegistryAddressPackageCount', 12);
    await press(fixture, host, 'Publish');
    expect(clean(dialog())).toContain('CPE or registry Missing for 12 packages');
    expect(clean(dialog())).not.toContain('Dependencies');
    await type(fixture, fieldOf(dialog()!, 'Reason for the missing data'), 'Supplier');
    await press(fixture, dialog()!, 'Show packages');
    expect(events.showRowPackages).not.toHaveBeenCalled();
    await press(fixture, dialog()!, 'Discard');
    expect(events.showRowPackages).toHaveBeenCalledExactlyOnceWith('no_cpe_or_registry_address');
    expect(dialog()).toBeNull();
  });

  it('is replaced by the settings hint when the product forbids gaps', async () => {
    const { fixture, host } = await show({ release: gaps, product: { publish_only_when_complete: true } });
    await press(fixture, host, 'Publish');
    expect(clean(dialog())).toContain('This product can publish only complete SBOMs. 3 questions remain unresolved.');
    expect(find(dialog()!, 'Product settings')!.getAttribute('href')).toBe('/project/acme/task/gateway/releases/gateway-id/settings');
    expect(find(dialog()!, 'Publish')).toBeUndefined();
  });

  it('Publish shows the manufacturer fields when it is missing', async () => {
    const { fixture, host, api, context } = await show({ manufacturer: nobody });
    const reload = vi.fn()
      .mockImplementationOnce(() => context.changeSender.storeLoadedPage(buildSbomPage({ change_key: 'k1' }), { productName: 'gateway', releaseVersion: '2.4.0', publishedVersion: null, manufacturer: nobody }))
      .mockImplementation(() => context.changeSender.storeLoadedPage(buildSbomPage({ change_key: 'k2' }), {
        productName: 'gateway', releaseVersion: '2.4.0', publishedVersion: null, manufacturer: { name: 'Acme GmbH', contact: 'security@acme.example', managed: false },
      }));
    fixture.componentRef.setInput('context', { ...context, reloadAndShow: () => defer(() => of(reload())) });
    await press(fixture, host, 'Publish');
    await type(fixture, fieldOf(dialog()!, 'Company'), 'Acme GmbH');
    await type(fixture, fieldOf(dialog()!, 'Website or email'), 'acme');
    expect(isOff(find(dialog()!, 'Publish'))).toBe(true);
    await type(fixture, fieldOf(dialog()!, 'Website or email'), 'security@acme.example');
    await press(fixture, dialog()!, 'Publish');
    expect(api.saveManufacturer).toHaveBeenCalledExactlyOnceWith('acme', { name: 'Acme GmbH', contact: 'security@acme.example' });
    expect(context.onManufacturerSaved).toHaveBeenLastCalledWith({ name: 'Acme GmbH', contact: 'security@acme.example', managed: false });
    expect(api.publishReleaseSbom).toHaveBeenCalledExactlyOnceWith('r1', expect.objectContaining({ change_key: 'k2' }));
  });

  it('shows an incomplete managed manufacturer without a way to change it', async () => {
    const { fixture, host } = await show({ manufacturer: { name: 'Acme GmbH', managed: true } });
    await press(fixture, host, 'Publish');
    expect(clean(dialog())).toContain('This item is managed by the server configuration and cannot be changed here.');
    expect(fieldOf(dialog()!, 'Company')).toMatchObject({ disabled: true, value: 'Acme GmbH' });
    expect(fieldOf(dialog()!, 'Website or email')).toMatchObject({ disabled: true, value: '' });
    expect(isOff(find(dialog()!, 'Publish'))).toBe(true);
  });

  it('names who can choose a signing cache', async () => {
    const { fixture, host } = await show({ manufacturer: { ...acme, signing_cache: null } });
    await press(fixture, host, 'Publish');
    expect(clean(dialog())).toContain('Not signed An admin can choose a cache');
    fixture.componentRef.setInput('canChooseCache', true);
    await settle(fixture);
    expect(find(dialog()!, 'Choose a cache')!.getAttribute('href')).toBe('/project/acme/sbom');
  });

  it('the next release has Create release instead of Publish', async () => {
    const { fixture, host, events } = await show({ release: { version: null } });
    expect(clean(host)).toBe('Create release');
    await press(fixture, host, 'Create release');
    expect(events.createRelease).toHaveBeenCalledTimes(1);
  });

  it('two clicks send one request and the dialog stays open meanwhile', async () => {
    const { fixture, host, api } = await show();
    api.publishReleaseSbom.mockReturnValue(NEVER);
    await press(fixture, host, 'Publish');
    const button = find(dialog()!, 'Publish')!;
    button.click();
    button.click();
    await settle(fixture);
    button.click();
    expect(api.publishReleaseSbom).toHaveBeenCalledTimes(1);
    expect(find(dialog()!, 'Close')!.disabled).toBe(true);
  });

  it('a lost reply does not publish twice', async () => {
    const { fixture, host, api, events } = await show();
    api.publishReleaseSbom.mockReturnValue(throwError(() => new ApiError('Offline', 0)));
    api.listPublishedSbomVersions.mockReturnValue(of([buildPublishedSbomVersion()]));
    await press(fixture, host, 'Publish');
    await press(fixture, dialog()!, 'Publish');
    expect(api.publishReleaseSbom).toHaveBeenCalledTimes(1);
    expect(events.published).toHaveBeenCalledTimes(1);
  });

  it('a change of another person keeps the reason and a second click publishes', async () => {
    const { fixture, host, api, events } = await show({ release: gaps });
    api.publishReleaseSbom.mockReturnValueOnce(throwError(() => new ApiError('The release was changed meanwhile.', 409, 'release_changed_meanwhile')));
    await press(fixture, host, 'Publish');
    await type(fixture, fieldOf(dialog()!, 'Reason for the missing data'), 'Supplier');
    await press(fixture, dialog()!, 'Publish');
    expect(clean(dialog())).toContain('Another person or a newer build changed this release. Check the values and publish again.');
    expect(fieldOf(dialog()!, 'Reason for the missing data')!.value).toBe('Supplier');
    expect(events.published).not.toHaveBeenCalled();
    await press(fixture, dialog()!, 'Publish');
    expect(events.published).toHaveBeenCalledTimes(1);
  });

  it('a busy server is named with its wait time and publishes nothing', async () => {
    const { fixture, host, api } = await show();
    api.publishReleaseSbom.mockReturnValue(throwError(() => new ApiError('The server is busy. Try again in 5 seconds.', 503, undefined, 5)));
    await press(fixture, host, 'Publish');
    await press(fixture, dialog()!, 'Publish');
    expect(clean(dialog())).toContain('The server is busy. Try again in 5 seconds.');
    expect(clean(dialog())).not.toContain('The server did not answer.');
  });

  it.each([['commit_mismatch', 'The release has another commit.'], ['delete_in_progress', 'An admin deletes the builds of this release.']])(
    'shows the text of the server for %s',
    async (code, message) => {
      const { fixture, host, api } = await show();
      api.publishReleaseSbom.mockReturnValue(throwError(() => new ApiError(message, 409, code)));
      await press(fixture, host, 'Publish');
      await press(fixture, dialog()!, 'Publish');
      expect(clean(dialog())).toContain(message);
    },
  );
});
