/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { HttpResponse } from '@angular/common/http';
import { TestBed } from '@angular/core/testing';
import { NEVER, Observable, Subject, of, throwError } from 'rxjs';
import type { ChangedPackage, PackagesWithChange, ProductRequest, ProductResponse, PublishedSbom, PublishedSbomChanges, PublishedSbomVersion, ReleaseSummary, SbomFileFormat } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { type ConfirmRequest, ConfirmService } from '@shared/confirm';
import { buildProduct, buildReleaseSummary } from '@shared/releases/release.testing';
import { buildAnswerContext, releaseSbomPageTestActions } from '../release-sbom-page-actions.testing';
import { buildPublishedSbomVersion } from '../sbom-page.testing';
import { PublishedVersionsComponent } from './published-versions.component';

const { clean, find, press, settle } = releaseSbomPageTestActions;
const first = buildPublishedSbomVersion();
const second = buildPublishedSbomVersion({
  document_version: 2, published_at: '2026-12-13T10:00:00', published_by: 'builder', complete: false, open_questions: 3, reason: 'Firmware of a supplier', attachment_status: 'NoRelease', attachment_url: null,
  changes: {
    added: [{ name: 'zstd', version: '1.5.6' }], added_count: 1, removed: [], removed_count: 0,
    changed: [{ name: 'ring', version: '0.17.8', values: [{ field: 'license', before: 'MIT', after: 'ISC' }] }], changed_count: 201,
    packages_by_change: [{ field: 'license', change: 'changed', count: 201 }], license_texts_changed: false,
  },
});

const productVersions: PublishedSbomVersion[] = [
  { id: 's5', version: '2.5.0', document_version: 1, published_at: '2026-12-20T10:00:00' },
  { id: 's4', version: '2.4.0', document_version: 2, published_at: second.published_at },
  { id: 's3', version: '2.4.0', document_version: 1, published_at: first.published_at },
  { id: 's2', version: '2.3.0', document_version: 2, published_at: '2026-11-02T10:00:00' },
  { id: 's1', version: '2.3.0', document_version: 1, published_at: '2026-11-01T10:00:00' },
];

interface Shown {
  productVersions?: PublishedSbomVersion[] | Observable<PublishedSbomVersion[]>;
  versions?: Observable<PublishedSbom[]>;
  product?: Partial<ProductResponse>;
  release?: Partial<ReleaseSummary>;
  canEdit?: boolean;
}

async function show({ versions = of([second, first]), productVersions = [], product = {}, release = {}, canEdit = true }: Shown = {}) {
  const api = {
    listPublishedSbomVersions: vi.fn(() => versions),
    listProductPublishedSboms: vi.fn((_product: string) => (Array.isArray(productVersions) ? of(productVersions) : productVersions)),
    getPublishedSbomChanges: vi.fn((_release: string, _version: number, _comparedSbom: string): Observable<PublishedSbomChanges> => NEVER),
    downloadSbomFile: vi.fn((_release: string, _version: number, _format: SbomFileFormat): Observable<HttpResponse<Blob>> => NEVER),
    reattachFilesToRelease: vi.fn((_release: string, _version: number): Observable<PublishedSbom> => of({ ...second, attachment_status: 'Attached' })),
    updateProduct: vi.fn((_project: string, _task: string, _product: string, _changes: ProductRequest) => of(buildProduct())),
  };
  const notify = { failure: vi.fn() };
  const confirm = vi.fn((request: ConfirmRequest) => request.action());
  TestBed.configureTestingModule({
    imports: [PublishedVersionsComponent],
    providers: [{ provide: SbomApiService, useValue: api }, { provide: NotifyService, useValue: notify }, { provide: ConfirmService, useValue: { confirm } }],
  });
  const fixture = TestBed.createComponent(PublishedVersionsComponent);
  const context = buildAnswerContext({ canEdit });
  const inputs = { context, product: buildProduct(product), release: buildReleaseSummary(release), gitHostName: 'GitHub' };
  for (const [name, value] of Object.entries(inputs)) fixture.componentRef.setInput(name, value);
  await settle(fixture);
  const host = fixture.nativeElement as HTMLElement;
  return { fixture, api, notify, confirm, context, host, rows: () => [...host.querySelectorAll('.versions > li')] };
}

describe('PublishedVersionsComponent', () => {
  it('shows that it loads instead of an empty list before the first answer', async () => {
    const { host } = await show({ versions: NEVER });
    expect(clean(host)).toContain('Loading');
    expect(clean(host)).not.toContain('Nothing is published');
  });

  it('published versions: number, date, state, both files with signature, public key, what changed, Git host state with Try again', async () => {
    const { fixture, api, rows } = await show();
    const [newest, oldest] = rows();
    for (const part of ['SBOM 2', '3 open questions', 'builder, Dec 13, 2026', 'Firmware of a supplier', 'No release for v2.4.0 on GitHub yet', 'Changes since SBOM 1: 1 added, 201 changed']) expect(clean(newest)).toContain(part);
    for (const part of ['SBOM 1', 'Complete', 'owner, Dec 12, 2026', 'Attached to release v2.4.0 on GitHub']) expect(clean(oldest)).toContain(part);
    expect(oldest.querySelector('a')!.href).toBe('https://git.example/acme/gateway/releases/tag/v2.4.0');
    const fields = [...newest.querySelectorAll<HTMLInputElement>('gr-copy-field input')].map((field) => [field.getAttribute('aria-label'), field.value]);
    expect(fields).toEqual([['Signature of the CycloneDX file', second.cyclonedx_signature], ['Signature of the SPDX file', second.spdx_signature], ['Public key', second.public_key]]);
    await press(fixture, newest, 'Download SPDX, SBOM 2');
    await press(fixture, oldest, 'Download CycloneDX, SBOM 1');
    expect(api.downloadSbomFile.mock.calls).toEqual([['r1', 2, 'spdx'], ['r1', 1, 'cyclonedx']]);
    await press(fixture, newest, 'Try again');
    expect(api.reattachFilesToRelease).toHaveBeenCalledExactlyOnceWith('r1', 2);
    expect(clean(rows()[0])).toContain('Attached to release v2.4.0 on GitHub');
  });

  it('an incomplete version without an open question is Incomplete', async () => {
    const { rows } = await show({ versions: of([buildPublishedSbomVersion({ complete: false, open_questions: 0, reason: 'Firmware of a supplier' })]) });
    expect(clean(rows()[0].querySelector('gr-status-badge .label'))).toBe('Incomplete');
    expect(clean(rows()[0])).toContain('Firmware of a supplier');
  });

  it('counts packages with unknown dependencies of complete and incomplete versions', async () => {
    const { rows } = await show({ versions: of([{ ...second, unknown_dependency_package_count: 1 }, { ...first, unknown_dependency_package_count: 63 }]) });
    expect(clean(rows()[0])).toContain('1 package with unknown dependencies');
    expect(clean(rows()[1])).toContain('63 packages with unknown dependencies');
  });

  it('names the API key that published a version', async () => {
    const { rows } = await show({ versions: of([buildPublishedSbomVersion({ published_by: null, published_by_key: 'release-ci' })]) });
    expect(clean(rows()[0])).toContain('release-ci, Dec 12, 2026');
  });

  it('lists the changed packages after a click', async () => {
    const { fixture, rows } = await show();
    const details = rows()[0].querySelector('details')!;
    expect(clean(details)).not.toContain('zstd');
    details.open = true;
    details.dispatchEvent(new Event('toggle'));
    await settle(fixture);
    expect(clean(details)).toBe('Changes since SBOM 1: 1 added, 201 changed Added packages zstd 1.5.6 Changed license (201) ring 0.17.8 MIT, now ISC and 200 more');
  });

  describe('comparison with another published version of the product', () => {
    const openDetails = async (fixture: Awaited<ReturnType<typeof show>>['fixture'], row: Element) => {
      const details = row.querySelector('details')!;
      details.open = true;
      details.dispatchEvent(new Event('toggle'));
      await settle(fixture);
      return details;
    };
    const choose = async (fixture: Awaited<ReturnType<typeof show>>['fixture'], details: Element, label: string) => {
      details.querySelector<HTMLElement>('gr-select button')!.click();
      await settle(fixture);
      [...document.querySelectorAll<HTMLElement>('[role="option"]')].find((option) => clean(option) === label)!.click();
      await settle(fixture);
    };

    it('starts with the previous version and shows the changes since the chosen one', async () => {
      const { fixture, api, rows } = await show({ productVersions });
      expect(api.listProductPublishedSboms).toHaveBeenCalledExactlyOnceWith('gateway-id');
      const details = await openDetails(fixture, rows()[0]);
      expect(clean(details.querySelector('gr-select'))).toContain('2.4.0');
      expect(clean(details)).toContain('zstd 1.5.6');
      expect(api.getPublishedSbomChanges).not.toHaveBeenCalled();

      details.querySelector<HTMLElement>('gr-select button')!.click();
      await settle(fixture);
      expect([...document.querySelectorAll('[role="option"]')].map(clean)).toEqual(['2.5.0', '2.4.0 (SBOM 1)', '2.3.0 (SBOM 2)', '2.3.0 (SBOM 1)']);
      details.querySelector<HTMLElement>('gr-select button')!.click();
      await settle(fixture);

      api.getPublishedSbomChanges.mockReturnValue(of({ ...second.changes!, added: [{ name: 'curl', version: '8.20.0' }], added_count: 1, changed: [], changed_count: 0, packages_by_change: [] }));
      await choose(fixture, details, '2.3.0 (SBOM 1)');
      expect(api.getPublishedSbomChanges).toHaveBeenCalledExactlyOnceWith('r1', 2, 's1');
      expect(clean(details.querySelector('summary'))).toBe('Changes since 2.3.0 (SBOM 1): 1 added');
      expect(clean(details)).toContain('curl 8.20.0');
      expect(clean(details)).not.toContain('zstd');

      await choose(fixture, details, '2.4.0 (SBOM 1)');
      expect(clean(details.querySelector('summary'))).toBe('Changes since SBOM 1: 1 added, 201 changed');
      expect(api.getPublishedSbomChanges).toHaveBeenCalledTimes(1);
    });

    it('a version without a previous one can be compared too', async () => {
      const { fixture, api, rows } = await show({ productVersions });
      const details = await openDetails(fixture, rows()[1]);
      expect(clean(details.querySelector('summary'))).toBe('Changes since another version');
      await choose(fixture, details, '2.3.0 (SBOM 2)');
      expect(api.getPublishedSbomChanges).toHaveBeenCalledExactlyOnceWith('r1', 1, 's2');
      expect(clean(details)).toContain('Comparing');
      expect(clean(details.querySelector('summary'))).toBe('Changes since 2.3.0 (SBOM 2)');
    });

    it('names a busy server and compares again', async () => {
      const { fixture, api, rows } = await show({ productVersions });
      const details = await openDetails(fixture, rows()[0]);
      api.getPublishedSbomChanges.mockReturnValue(throwError(() => new ApiError('The server is comparing other versions. Try again.', 503)));
      await choose(fixture, details, '2.5.0');
      expect(clean(details)).toContain('Failed to compare the versions The server is comparing other versions. Try again.');
      api.getPublishedSbomChanges.mockReturnValue(of(second.changes!));
      await press(fixture, details, 'Try Again');
      expect(clean(details)).toContain('zstd 1.5.6');
    });

    describe('live updates', () => {
      type Shown = Awaited<ReturnType<typeof show>>;
      const curlAdded: PublishedSbomChanges = { ...second.changes!, added: [{ name: 'curl', version: '8.20.0' }] };
      const requestCounts = ({ api }: Shown) => [api.listPublishedSbomVersions, api.listProductPublishedSboms].map(({ mock }) => mock.calls.length);
      const receiveUpdate = async ({ fixture, api }: Shown, release: Partial<ReleaseSummary> = {}, product: Partial<ProductResponse> = {}, versions = [second, first]) => {
        api.listPublishedSbomVersions.mockImplementation(() => of(versions.map((version) => ({ ...version }))));
        api.listProductPublishedSboms.mockImplementation(() => of(productVersions.map((version) => ({ ...version }))));
        fixture.componentRef.setInput('release', buildReleaseSummary(release));
        fixture.componentRef.setInput('product', buildProduct(product));
        await settle(fixture);
      };
      const closeDetails = async (fixture: Shown['fixture'], details: HTMLDetailsElement) => {
        details.open = false;
        details.dispatchEvent(new Event('toggle'));
        await settle(fixture);
      };

      it('keep the chosen comparison without another request', async () => {
        const shown = await show({ productVersions });
        const { fixture, api, rows } = shown;
        const details = await openDetails(fixture, rows()[0]);
        api.getPublishedSbomChanges.mockReturnValueOnce(of(curlAdded));
        await choose(fixture, details, '2.3.0 (SBOM 1)');
        for (const published of [null, { document_version: 2, published_at: second.published_at, open_questions: 3 }]) {
          await receiveUpdate(shown, { published });
          expect(clean(details)).toContain('curl 8.20.0');
          expect(api.getPublishedSbomChanges).toHaveBeenCalledTimes(1);
        }
      });

      it('keep a running comparison', async () => {
        const shown = await show({ productVersions });
        const { fixture, api, rows } = shown;
        const details = await openDetails(fixture, rows()[0]);
        const changes = new Subject<PublishedSbomChanges>();
        api.getPublishedSbomChanges.mockReturnValue(changes);
        await choose(fixture, details, '2.3.0 (SBOM 1)');
        await receiveUpdate(shown);
        changes.next(curlAdded);
        await settle(fixture);
        expect(clean(details)).toContain('curl 8.20.0');
        expect(api.getPublishedSbomChanges).toHaveBeenCalledTimes(1);
      });

      it('compare nothing while the section is closed', async () => {
        const shown = await show({ productVersions });
        const { fixture, api, rows } = shown;
        const details = await openDetails(fixture, rows()[0]);
        await choose(fixture, details, '2.3.0 (SBOM 1)');
        await closeDetails(fixture, details);
        await receiveUpdate(shown);
        expect(api.getPublishedSbomChanges).toHaveBeenCalledTimes(1);
        api.getPublishedSbomChanges.mockReturnValue(of(curlAdded));
        await openDetails(fixture, rows()[0]);
        expect(clean(details)).toContain('curl 8.20.0');
        await closeDetails(fixture, details);
        await receiveUpdate(shown);
        await openDetails(fixture, rows()[0]);
        expect(clean(details)).toContain('curl 8.20.0');
        expect(api.getPublishedSbomChanges).toHaveBeenCalledTimes(2);
      });

      it('load the lists again only after a new published SBOM', async () => {
        const attached: PublishedSbom = { ...second, attachment_status: 'Attached' };
        const shown = await show({ versions: of([first]), productVersions });
        await receiveUpdate(shown, { reading_newer_build: true }, {}, [first]);
        expect(requestCounts(shown)).toEqual([1, 1]);

        const published = { document_version: 2, published_at: second.published_at, open_questions: 0 };
        await receiveUpdate(shown, { published }, {}, [attached, first]);
        expect(shown.rows()).toHaveLength(2);
        await receiveUpdate(shown, { published }, { releases: [buildReleaseSummary({ published })] }, [attached, first]);
        expect(requestCounts(shown)).toEqual([2, 2]);

        const otherRelease = buildReleaseSummary({ id: 'r2', version: '2.5.0', published: { ...published, document_version: 1 } });
        await receiveUpdate(shown, { published }, { releases: [otherRelease, buildReleaseSummary({ published })] }, [attached, first]);
        expect(requestCounts(shown)).toEqual([2, 3]);
      });

      it('show the newest state of files that are not attached yet', async () => {
        const attached: PublishedSbom = { ...second, attachment_status: 'Attached' };
        const shown = await show({ versions: of([{ ...second, attachment_status: 'Waiting' }, first]), productVersions });
        expect(clean(shown.rows()[0])).toContain('Waiting for GitHub');
        await receiveUpdate(shown, {}, {}, [attached, first]);
        expect(clean(shown.rows()[0])).toContain('Attached to release v2.4.0 on GitHub');
        await receiveUpdate(shown, {}, {}, [attached, first]);
        expect(requestCounts(shown)).toEqual([2, 1]);
      });
    });

    it('a failed list of all published versions keeps the downloads and can be loaded again', async () => {
      const { fixture, api, rows } = await show({ productVersions: throwError(() => new ApiError('Busy', 503)) });
      expect(find(rows()[1], 'Download CycloneDX, SBOM 1')).toBeDefined();
      const details = await openDetails(fixture, rows()[1]);
      expect(clean(details)).toContain('Failed to load the other published versions Busy');
      api.listProductPublishedSboms.mockReturnValue(of(productVersions));
      await press(fixture, details, 'Try Again');
      expect(details.querySelector('gr-select')).not.toBeNull();
      expect(api.listPublishedSbomVersions).toHaveBeenCalledTimes(1);
    });

    it('offers the stored comparison again after its release was deleted', async () => {
      const { fixture, api, rows } = await show({ versions: of([{ ...second, document_version: 1, previous_release_version: '2.2.0' }]), productVersions });
      const details = await openDetails(fixture, rows()[0]);
      expect(clean(details.querySelector('gr-select'))).toContain('2.2.0');
      expect(clean(details.querySelector('summary'))).toBe('Changes since 2.2.0: 1 added, 201 changed');
      await choose(fixture, details, '2.5.0');
      expect(clean(details)).toContain('Comparing');
      await choose(fixture, details, '2.2.0');
      expect(clean(details.querySelector('summary'))).toBe('Changes since 2.2.0: 1 added, 201 changed');
      expect(clean(details)).toContain('zstd 1.5.6');
      expect(api.getPublishedSbomChanges).toHaveBeenCalledTimes(1);
    });

    it('offers no comparison for the only published version', async () => {
      const { rows } = await show({ versions: of([first]), productVersions: [productVersions[2]] });
      expect(clean(rows()[0])).not.toContain('Changes since');
    });
  });

  it('the first SBOM of a release shows the changes since the previous release', async () => {
    const { rows } = await show({ versions: of([second, { ...first, previous_release_version: '2.3.0', changes: { ...second.changes!, added_count: 131 } }]) });
    expect(clean(rows()[0].querySelector('summary'))).toBe('Changes since SBOM 1: 1 added, 201 changed');
    expect(clean(rows()[1].querySelector('summary'))).toBe('Changes since 2.3.0: 131 added, 201 changed');
  });

  it('shows 8 packages of a long list and of a long row and the others on request', async () => {
    const crates = Array.from({ length: 200 }, (_, index) => ({ name: `crate-${index}`, version: '1.0' }));
    const changed = crates.map((crate): ChangedPackage => ({
      ...crate, values: [{ field: 'license', before: 'MIT', after: 'ISC' }, { field: 'cpe', before: null, after: `cpe:${crate.name}` }],
    }));
    const packages_by_change: PackagesWithChange[] = [{ field: 'license', change: 'changed', count: 200 }, { field: 'cpe', change: 'added', count: 312 }];
    const { fixture, rows } = await show({ versions: of([{ ...second, changes: { ...second.changes!, added: crates, added_count: 201, changed, changed_count: 500, packages_by_change } }]) });
    const details = rows()[0].querySelector('details')!;
    details.open = true;
    details.dispatchEvent(new Event('toggle'));
    await settle(fixture);
    const rowsOf = (title: string) => details.querySelectorAll(`ul[aria-label="${title}"] li`);

    expect(rowsOf('Added packages')).toHaveLength(8);
    await press(fixture, details, 'Show 200 of 201, Added packages');
    expect(rowsOf('Added packages')).toHaveLength(201);
    expect(clean(rowsOf('Added packages')[200])).toBe('and 1 more');
    expect(document.activeElement).toBe(rowsOf('Added packages')[8]);
    expect(find(details, 'Show 200 of 201, Added packages')).toBeUndefined();

    const newCpe = 'New CPE (312)';
    expect(rowsOf(newCpe)).toHaveLength(8);
    await press(fixture, details, `Show 200 of 312, ${newCpe}`);
    expect(rowsOf(newCpe)).toHaveLength(201);
    expect(clean(rowsOf(newCpe)[200])).toBe('and 112 more');

    const changedLicense = 'Changed license (200)';
    expect(rowsOf(changedLicense)).toHaveLength(1);
    expect(clean(rowsOf(changedLicense)[0])).toMatch(/crate-7 1.0, and 192 more MIT, now ISC$/);
    await press(fixture, details, `Show all 200, ${changedLicense}`);
    expect(clean(rowsOf(changedLicense)[0])).toMatch(/crate-199 1.0 MIT, now ISC$/);
    expect(document.activeElement).toBe(rowsOf(changedLicense)[0]);
  });

  it('customer link: Copy, or Turn on when the page is off, a note for a managed product', async () => {
    const { fixture, api, confirm, context, host } = await show();
    expect(clean(host)).toContain('Customer page is off');
    await press(fixture, host, 'Turn on');
    expect(confirm.mock.calls[0][0]).toMatchObject({ target: 'gateway', consequence: 'Anyone with the link can view the published SBOMs of gateway.' });
    expect(api.updateProduct).toHaveBeenCalledExactlyOnceWith('acme', 'gateway', 'gateway-id', { public_page: true });
    expect(context.reloadOnReleaseChange).toHaveBeenCalledTimes(1);
    fixture.componentRef.setInput('product', buildProduct({ public_page: true }));
    await settle(fixture);
    expect(host.querySelector<HTMLInputElement>('.customer-page input')!.value).toBe('https://gradient.example/sbom/gateway-id');
    fixture.componentRef.setInput('product', buildProduct({ managed: true }));
    await settle(fixture);
    expect(clean(host)).toContain('Managed by configuration');
    expect(find(host, 'Turn on')).toBeUndefined();
  });

  it('a viewer sees files and states, but no action that fails', async () => {
    const { host } = await show({ canEdit: false });
    expect(find(host, 'Download SPDX, SBOM 2')).toBeDefined();
    expect(clean(host)).toContain('No release for v2.4.0 on GitHub yet');
    expect(find(host, 'Try again')).toBeUndefined();
    expect(find(host, 'Turn on')).toBeUndefined();
  });

  it('a file without a signature says so', async () => {
    const { rows } = await show({ versions: of([{ ...first, cyclonedx_signature: null, spdx_signature: null, public_key: null }]) });
    expect(clean(rows()[0])).toContain('Not signed');
  });

  it('is empty before the first publish', async () => {
    const { host } = await show({ versions: of([]) });
    expect(clean(host)).toContain('Nothing is published');
  });

  it('keeps the list when a reload fails and names a failed first load', async () => {
    const { fixture, api, host, rows } = await show();
    api.listPublishedSbomVersions.mockReturnValue(throwError(() => new ApiError('Busy', 503)));
    fixture.componentRef.setInput('release', buildReleaseSummary({ published: { document_version: 3, published_at: '2026-12-14T10:00:00', open_questions: 0 } }));
    await settle(fixture);
    expect(api.listPublishedSbomVersions).toHaveBeenCalledTimes(2);
    expect(rows()).toHaveLength(2);
    TestBed.resetTestingModule();
    const failed = await show({ versions: throwError(() => new ApiError('Busy', 503)) });
    expect(clean(failed.host)).toContain('Failed to load the published versions');
    failed.api.listPublishedSbomVersions.mockReturnValue(of([first]));
    await press(failed.fixture, failed.host, 'Try Again');
    expect(failed.rows()).toHaveLength(1);
    expect(host).toBeDefined();
  });

  it('names a failed Try again', async () => {
    const { fixture, api, notify, rows } = await show();
    const error = new ApiError('Not supported yet', 409);
    api.reattachFilesToRelease.mockReturnValue(throwError(() => error));
    await press(fixture, rows()[0], 'Try again');
    expect(notify.failure).toHaveBeenCalledExactlyOnceWith('Failed to attach the files', error);
  });
});
