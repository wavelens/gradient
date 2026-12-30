/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { Title } from '@angular/platform-browser';
import { ActivatedRoute, convertToParamMap } from '@angular/router';
import { Observable, Subject, of, throwError } from 'rxjs';
import type { CustomerPage, PublishedSbomRelease } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { AuthService } from '@core/services/auth.service';
import { NotifyService } from '@core/services/notify.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { routes } from '../../../app.routes';
import { PublishedSbomFilesComponent } from './published-sbom-files.component';

const buildRelease = (version: string, fields: Partial<PublishedSbomRelease> = {}): PublishedSbomRelease => ({
  id: `release-${version}`, version, document_version: 1, published_at: '2026-12-12T12:00:00Z', complete: true, open_questions: 0, reason: null,
  unknown_dependency_package_count: 0, cyclonedx_signature: 'c2ln', spdx_signature: 'c2ln', public_key: 'acme:a2V5', ...fields,
});
const buildPage = (fields: Partial<CustomerPage> = {}): CustomerPage => ({
  product: 'Gateway', company: 'Acme GmbH', security_contact: 'security@acme.example', releases: [buildRelease('2.4.0')], more_releases: false, ...fields,
});

async function show(answer: Observable<CustomerPage>, initialized$: Observable<boolean> = of(true)) {
  const getCustomerPage = vi.fn((_product: string, _before?: string): Observable<CustomerPage> => answer);
  const copyToClipboard = vi.fn();
  TestBed.configureTestingModule({
    imports: [PublishedSbomFilesComponent],
    providers: [
      { provide: ActivatedRoute, useValue: { snapshot: { paramMap: convertToParamMap({ id: 'p1' }) } } },
      { provide: AuthService, useValue: { initialized$ } },
      { provide: NotifyService, useValue: { copyToClipboard } },
      { provide: SbomApiService, useValue: { getCustomerPage } },
    ],
  });
  const fixture = TestBed.createComponent(PublishedSbomFilesComponent);
  document.body.append(fixture.nativeElement);
  const page = fixture.nativeElement as HTMLElement;
  const settle = async () => {
    fixture.detectChanges();
    await fixture.whenStable();
    fixture.detectChanges();
  };
  await settle();
  const clean = (el: Element | null | undefined) => (el?.textContent ?? '').replace(/\s+/g, ' ').trim();
  const click = async (label: string) => {
    [...page.querySelectorAll<HTMLButtonElement>('button')].find((el) => clean(el).includes(label))!.click();
    await settle();
  };
  const link = (label: string) => page.querySelector<HTMLAnchorElement>(`a[aria-label="${label}"]`);
  return { fixture, page, getCustomerPage, copyToClipboard, settle, clean, click, link };
}

describe('PublishedSbomFilesComponent', () => {
  afterEach(() => {
    TestBed.resetTestingModule();
    document.querySelectorAll('app-published-sbom-files').forEach((el) => el.remove());
  });

  it('has the manufacturer above the product, a footer that names Gradient, no app header and footer', async () => {
    const { page, clean, fixture } = await show(of(buildPage()));
    expect([...page.querySelectorAll('h1')].map(clean)).toEqual(['Gateway']);
    expect(clean(page.querySelector('.page-layout__subtitle'))).toBe('Software Bill of Materials (SBOM)');
    expect(clean(page.querySelector('.manufacturer-header'))).toBe('Acme GmbH Security contact: security@acme.example');
    expect(clean(page).split('Acme GmbH')).toHaveLength(2);
    expect(clean(page.querySelector('.page-footer'))).toBe('Published with Gradient');
    expect(page.querySelector('.page-footer a')!.getAttribute('href')).toBe('https://gradient.ci');
    expect(TestBed.inject(Title).getTitle()).toBe('Gateway · Acme GmbH');
    expect(document.querySelector('meta[name=robots]')!.getAttribute('content')).toBe('noindex');
    fixture.destroy();
    expect(document.querySelector('meta[name=robots]')).toBeNull();
    expect(routes.find(({ path }) => path === 'sbom/:id')!.data).toEqual({ hideHeader: true, hideFooter: true, hideGradientLogo: true, showErrorsInPage: true });
  });

  it('needs no sign-in and waits until a rejected session is gone', async () => {
    const route = routes.find(({ path }) => path === 'sbom/:id')!;
    expect(route.canActivate).toBeUndefined();
    expect(route.resolve).toBeUndefined();
    const initialized = new Subject<boolean>();
    const { getCustomerPage, settle, page, clean } = await show(of(buildPage()), initialized);
    expect(getCustomerPage).not.toHaveBeenCalled();
    initialized.next(true);
    await settle();
    expect(getCustomerPage).toHaveBeenCalledExactlyOnceWith('p1');
    expect(clean(page)).not.toContain('Sign In');
  });

  it('has a card for the newest release and a list of the others with both files and one help line', async () => {
    const releases = [buildRelease('2.4.0'), buildRelease('2.3.0', { id: 'r2', document_version: 3, published_at: '2026-11-02T12:00:00Z' })];
    const { page, clean, link, click } = await show(of(buildPage({ releases })));
    expect([...page.querySelectorAll('h2')].map(clean)).toEqual(['2.4.0', 'Other releases']);
    expect([...page.querySelectorAll('h3')].map(clean)).toEqual(['2.3.0']);
    expect(clean(page)).toContain('Dec 12, 2026');
    expect(clean(page)).toContain('Updated Nov 2, 2026');
    expect(clean(page).split('Read by most tools')).toHaveLength(2);
    expect(link('Download CycloneDX for 2.4.0')!.getAttribute('href')).toMatch(/\/published-sboms\/p1\/2\.4\.0\/cyclonedx\?document_version=1$/);
    expect(link('Download SPDX for 2.3.0')!.getAttribute('href')).toMatch(/\/published-sboms\/p1\/2\.3\.0\/spdx\?document_version=3$/);
    expect(link('Download CycloneDX for 2.4.0')!.hasAttribute('download')).toBe(true);
    expect(link('Download CycloneDX signature for 2.4.0')!.getAttribute('href')).toContain('/cyclonedx.sig?document_version=1');
    expect(link('Download SPDX signature for 2.4.0')!.getAttribute('href')).toContain('/spdx.sig?document_version=1');
    const publicKeys = () => [...page.querySelectorAll<HTMLInputElement>('gr-copy-field input')].map((input) => input.value);
    expect(publicKeys()).toEqual(['acme:a2V5']);
    expect(link('Download CycloneDX signature for 2.3.0')).toBeNull();
    const signature = page.querySelector<HTMLButtonElement>('button[aria-label="Signature of 2.3.0"]')!;
    expect(signature.getAttribute('aria-expanded')).toBe('false');
    await click('Signature');
    expect(signature.getAttribute('aria-expanded')).toBe('true');
    expect(page.querySelector(`#${signature.getAttribute('aria-controls')}`)!.querySelector('gr-copy-field')).not.toBeNull();
    expect(link('Download CycloneDX signature for 2.3.0')!.getAttribute('href')).toContain('/cyclonedx.sig?document_version=3');
    expect(link('Download SPDX signature for 2.3.0')!.getAttribute('href')).toContain('/spdx.sig?document_version=3');
    expect(publicKeys()).toEqual(['acme:a2V5', 'acme:a2V5']);
    await click('Signature');
    expect(publicKeys()).toEqual(['acme:a2V5']);
  });

  it('keeps special characters of a version in the address of its files', async () => {
    const { link } = await show(of(buildPage({ releases: [buildRelease('2.4/rc 1?')] })));
    expect(link('Download CycloneDX for 2.4/rc 1?')!.getAttribute('href')).toContain('/p1/2.4%2Frc%201%3F/cyclonedx?');
  });

  it('shows Not signed instead of signature and public key', async () => {
    const { page, clean, link } = await show(of(buildPage({ releases: [buildRelease('1.0', { cyclonedx_signature: null, spdx_signature: null, public_key: null })] })));
    expect(clean(page)).toContain('Not signed');
    expect(page.querySelector('gr-copy-field')).toBeNull();
    expect(link('Download CycloneDX signature for 1.0')).toBeNull();
    expect(clean(page)).not.toContain('Other releases');
  });

  it('links the signature check guide only for signed files', async () => {
    const unsigned = { cyclonedx_signature: null, spdx_signature: null, public_key: null };
    const releases = [buildRelease('3.0'), buildRelease('2.0', { id: 'r2' }), buildRelease('1.0', { id: 'r1', ...unsigned })];
    const { page, clean, click } = await show(of(buildPage({ releases })));
    const guideLinks = () => [...page.querySelectorAll<HTMLAnchorElement>('a')].filter((a) => clean(a) === 'open_in_newHow to check the signature');
    expect(guideLinks().map((a) => a.getAttribute('href'))).toEqual(['https://gradient.ci/docs/guides/cyber-resilience-act/#signature-check']);
    expect(guideLinks()[0].closest('.newest-release')).not.toBeNull();
    expect(guideLinks()[0].target).toBe('_blank');
    await click('Signature');
    expect(guideLinks()).toHaveLength(2);
    expect(guideLinks()[1].closest('.other-release-signature')).not.toBeNull();
  });

  it('shows the reason of an incomplete one', async () => {
    const releases = [buildRelease('2.0', { complete: false, reason: 'One supplier has not answered yet.' }), buildRelease('1.0')];
    const { page, clean } = await show(of(buildPage({ releases })));
    expect([...page.querySelectorAll('gr-status-badge')].map((badge) => clean(badge.querySelector('.label')))).toEqual(['Incomplete', 'Complete']);
    expect(clean(page)).toContain('One supplier has not answered yet.');
  });

  it('counts the open questions of incomplete releases above the reason', async () => {
    const incomplete = (open_questions: number) => ({ complete: false, reason: 'One supplier has not answered yet.', open_questions });
    const releases = [buildRelease('4.0', incomplete(3)), buildRelease('3.0', incomplete(1)), buildRelease('2.0', incomplete(0)), buildRelease('1.0')];
    const { page, clean } = await show(of(buildPage({ releases })));
    const counts = [...page.querySelectorAll('.open-questions')];
    expect(counts.map((count) => clean(count.firstElementChild))).toEqual(['3 open questions', '1 open question']);
    expect(counts.map((count) => clean(count.nextElementSibling))).toEqual(Array(2).fill('One supplier has not answered yet.'));
    expect(counts.every((count) => count.querySelector('gr-label-help'))).toBe(true);
    expect(clean(page).split('One supplier has not answered yet.')).toHaveLength(4);
  });

  it('links only an email or website address as security contact', async () => {
    const first = await show(of(buildPage()));
    expect(first.page.querySelector('a[href="mailto:security@acme.example"]')).not.toBeNull();
    first.fixture.destroy();
    TestBed.resetTestingModule();
    const second = await show(of(buildPage({ security_contact: 'https://acme.example/security.txt' })));
    expect(second.page.querySelector('a[href="https://acme.example/security.txt"]')).not.toBeNull();
    second.fixture.destroy();
    TestBed.resetTestingModule();
    const third = await show(of(buildPage({ security_contact: 'javascript:alert(1)' })));
    expect(third.clean(third.page)).toContain('javascript:alert(1)');
    expect(third.page.querySelector('a[href^="javascript"]')).toBeNull();
    third.fixture.destroy();
    TestBed.resetTestingModule();
    const fourth = await show(of(buildPage({ security_contact: null })));
    expect(fourth.clean(fourth.page.querySelector('.manufacturer-header'))).toBe('Acme GmbH');
    fourth.fixture.destroy();
    TestBed.resetTestingModule();
    const fifth = await show(of(buildPage({ company: null, security_contact: null })));
    expect(fifth.page.querySelector('.manufacturer-header')).toBeNull();
  });

  it('counts packages with unknown dependencies of complete and incomplete releases', async () => {
    const releases = [
      buildRelease('3.0', { unknown_dependency_package_count: 63 }),
      buildRelease('2.0', { complete: false, open_questions: 2, unknown_dependency_package_count: 1 }),
      buildRelease('1.0'),
    ];
    const { page, clean } = await show(of(buildPage({ releases })));
    const lines = [...page.querySelectorAll('.missing-contents')].map((contents) => [...contents.querySelectorAll('.open-questions > span')].map(clean));
    expect(lines).toEqual([['63 packages with unknown dependencies'], ['1 package with unknown dependencies', '2 open questions']]);
  });

  it('copies and saves the PGP key beside the security contact and shows nothing without a key', async () => {
    const key = '-----BEGIN PGP PUBLIC KEY BLOCK-----\n\nmDMEaA==\n-----END PGP PUBLIC KEY BLOCK-----';
    const createObjectURL = vi.spyOn(URL, 'createObjectURL').mockReturnValue('blob:key');
    vi.spyOn(URL, 'revokeObjectURL').mockReturnValue();
    const saved: string[] = [];
    vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(function (this: HTMLAnchorElement) { saved.push(this.download); });
    const { page, clean, click, copyToClipboard, fixture } = await show(of(buildPage({ report_encryption_key: key })));
    expect(clean(page.querySelector('.manufacturer-header'))).toContain('PGP key for security reports');
    await click('Copy');
    expect(copyToClipboard).toHaveBeenCalledExactlyOnceWith(key, 'PGP key for security reports');
    page.querySelector<HTMLButtonElement>('button[aria-label="Download PGP key for security reports"]')!.click();
    expect(saved).toEqual(['pgp-key-security-reports.asc']);
    expect(await (createObjectURL.mock.calls[0][0] as Blob).text()).toBe(key);
    vi.restoreAllMocks();
    fixture.destroy();
    TestBed.resetTestingModule();
    const without = await show(of(buildPage()));
    expect(without.clean(without.page)).not.toContain('PGP');
  });

  it('adds releases with Show older and moves the focus to the first of them', async () => {
    const { page, getCustomerPage, click, clean } = await show(of(buildPage({ more_releases: true })));
    getCustomerPage.mockReturnValueOnce(throwError(() => new ApiError('connection pool timed out', 500)));
    await click('Show older');
    expect(clean(page)).toContain('Failed to load other releases.');
    expect(clean(page)).not.toContain('connection pool');
    getCustomerPage.mockReturnValueOnce(of(buildPage({ releases: [buildRelease('2.3.0'), buildRelease('2.2.0')], more_releases: false })));
    await click('Show older');
    expect(getCustomerPage).toHaveBeenLastCalledWith('p1', 'release-2.4.0');
    expect([...page.querySelectorAll('.other-release-version')].map(clean)).toEqual(['2.3.0', '2.2.0']);
    expect(clean(document.activeElement)).toBe('2.3.0');
    expect(clean(page)).not.toContain('Show older');
    expect(clean(page)).not.toContain('Failed to load');
  });

  it.each([404, 400])('an unknown product shows not found (%i)', async (status) => {
    const { page, clean } = await show(throwError(() => new ApiError('Product p1 not found', status)));
    expect(clean(page)).toContain("Page Not FoundThe page doesn't exist or the company disabled it.");
    expect(page.querySelector('.manufacturer-header')).toBeNull();
    expect(TestBed.inject(Title).getTitle()).toBe('Page Not Found');
  });

  it('shows no server text when loading fails and can try again', async () => {
    const { page, clean, click, getCustomerPage } = await show(throwError(() => new ApiError('connection pool timed out', 500)));
    expect(clean(page)).toContain('Failed to load the published SBOMs');
    expect(clean(page)).not.toContain('connection pool');
    getCustomerPage.mockReturnValueOnce(of(buildPage()));
    await click('Try Again');
    expect(clean(page.querySelector('h1'))).toBe('Gateway');
  });

  it('says No SBOM published yet', async () => {
    const { page, clean } = await show(of(buildPage({ releases: [] })));
    expect(clean(page.querySelector('gr-empty-state'))).toContain('No SBOM published yet');
    expect(clean(page)).not.toContain('most tools');
  });
});
