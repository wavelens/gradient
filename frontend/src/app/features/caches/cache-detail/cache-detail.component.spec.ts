/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, convertToParamMap, provideRouter } from '@angular/router';
import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { NEVER, of, throwError } from 'rxjs';
import { ApiError } from '@core/services/api.service';
import { CacheDetailComponent } from './cache-detail.component';
import { CachesService } from '@core/services/caches.service';
import { AuthService } from '@core/services/auth.service';
import { StarsService } from '@core/services/stars.service';
import { ConfigService } from '@core/services/config.service';
import { formatBytes } from '@shared/text';

const OWN_KEY = 'public.gradient.ci-main:74DUi4Ye579gUqzH4ziL9IyiJBlDpMRn9MBN8oNan9M=';
const UPSTREAM_KEY = 'cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=';

describe('CacheDetailComponent cache usage instructions', () => {
  function setup(cache: object | null = { name: 'main', public_key: OWN_KEY, public: true }) {
    const caches = {
      getCacheStats: vi.fn().mockReturnValue(of(null)),
      getSubscribers: () => NEVER,
    };
    TestBed.configureTestingModule({
      imports: [CacheDetailComponent],
      providers: [
        provideRouter([]),
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: CachesService, useValue: caches },
        {
          provide: ActivatedRoute,
          useValue: {
            snapshot: { paramMap: convertToParamMap({ cache: 'main' }), queryParamMap: convertToParamMap({}) },
            parent: { data: of({ cacheAccess: cache ? { cache } : undefined }) },
          },
        },
      ],
    });
    // ngOnInit directly rather than detectChanges: rendering pulls in the
    // metric charts, which is not what these assertions are about.
    const component = TestBed.createComponent(CacheDetailComponent).componentInstance;
    component.ngOnInit();
    return component;
  }

  // The server re-signs everything it serves, proxied paths included, so this
  // one key is all a client needs. Listing the upstream caches' keys made every user
  // of the cache configure a key for every cache it happens to proxy.
  it('trusts only the cache own signing key', () => {
    const component = setup();

    expect(component.trustedPublicKeys()).toEqual([OWN_KEY]);
    expect(component.nixConfSnippet()).toContain(OWN_KEY);
    expect(component.nixConfSnippet()).not.toContain(UPSTREAM_KEY);
  });

  it('builds the substituter URL from the server serve URL', () => {
    const component = setup();
    TestBed.inject(ConfigService).serveUrl = 'https://ci.example.org';
    component.ngOnInit();

    expect(component.nixConfSnippet()).toContain('extra-substituters = https://ci.example.org/cache/main');
    expect(component.installNetrcCommand).toContain('--server https://ci.example.org ');
  });

  // A cache whose key has not been generated yet must not render a snippet that
  // looks copy-pasteable but silently trusts nothing.
  it('says so when no key is available', () => {
    const component = setup(null);

    expect(component.trustedPublicKeys()).toEqual([]);
    expect(component.nixConfSnippet()).toContain('<unavailable>');
  });
});

describe('CacheDetailComponent loading', () => {
  it('shows the resolved cache at once and holds the stats with placeholders', () => {
    TestBed.configureTestingModule({
      imports: [CacheDetailComponent],
      providers: [
        provideRouter([]),
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: CachesService, useValue: { getCache: () => NEVER, getCacheStats: () => NEVER, getSubscribers: () => NEVER } },
        {
          provide: ActivatedRoute,
          useValue: {
            snapshot: { paramMap: convertToParamMap({ cache: 'main' }), queryParamMap: convertToParamMap({}) },
            parent: { data: of({ cacheAccess: { cache: { name: 'main', display_name: 'Main', active: true, public: true } } }) },
          },
        },
        { provide: StarsService, useValue: { starred: () => of(false), set: () => of(true) } },
      ],
    });
    const fixture = TestBed.createComponent(CacheDetailComponent);
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.querySelector('gr-loading-spinner')).toBeNull();
    expect(root.querySelector('h1')?.textContent).toContain('Main');
    expect(root.querySelectorAll('.stat-value gr-skeleton').length).toBe(5);
    expect(root.querySelectorAll('gr-metric-chart gr-skeleton').length).toBe(2);
  });

  it('shows failed stats as an error with Try Again, not as zeros', () => {
    const getCacheStats = vi.fn().mockReturnValueOnce(throwError(() => new ApiError('database is down', 500))).mockReturnValue(NEVER);
    TestBed.configureTestingModule({
      imports: [CacheDetailComponent],
      providers: [
        provideRouter([]),
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: CachesService, useValue: { getCache: () => NEVER, getCacheStats, getSubscribers: () => NEVER } },
        {
          provide: ActivatedRoute,
          useValue: {
            snapshot: { paramMap: convertToParamMap({ cache: 'main' }), queryParamMap: convertToParamMap({}) },
            parent: { data: of({ cacheAccess: { cache: { name: 'main', display_name: 'Main', active: true, public: true } } }) },
          },
        },
        { provide: StarsService, useValue: { starred: () => of(false), set: () => of(true) } },
      ],
    });
    const fixture = TestBed.createComponent(CacheDetailComponent);
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('Failed to load cache stats');
    expect(root.querySelector('gr-stat-card')).toBeNull();
    root.querySelector<HTMLButtonElement>('.gr-load-state__error button')?.click();
    fixture.detectChanges();
    expect(getCacheStats).toHaveBeenCalledTimes(2);
    expect(root.querySelector('gr-stat-card')?.textContent).toContain('Packages');
  });
});

describe('CacheDetailComponent empty and inactive caches', () => {
  function render(active: boolean, canEdit = false, isPublic = true, authenticated = false) {
    TestBed.configureTestingModule({
      imports: [CacheDetailComponent],
      providers: [
        provideRouter([]),
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: CachesService, useValue: { getCache: () => NEVER, getCacheStats: () => of({ total_packages: 0, total_bytes: 0, total_nar_bytes: 0, hours: [] }), getSubscribers: () => NEVER } },
        {
          provide: ActivatedRoute,
          useValue: {
            snapshot: { paramMap: convertToParamMap({ cache: 'main' }), queryParamMap: convertToParamMap({}) },
            parent: { data: of({ cacheAccess: { cache: { name: 'main', display_name: 'Main', active, public: isPublic }, access: { managed: false, canEdit, canTrigger: canEdit } } }) },
          },
        },
        { provide: StarsService, useValue: { starred: () => of(false), set: () => of(true) } },
        { provide: AuthService, useValue: { isAuthenticated: () => authenticated, user: () => null } },
      ],
    });
    const fixture = TestBed.createComponent(CacheDetailComponent);
    fixture.detectChanges();
    return fixture.nativeElement as HTMLElement;
  }

  it('replaces storage and traffic with one line while the cache has no packages', () => {
    const root = render(true);
    expect(root.querySelector('[data-testid="no-packages"]')?.textContent).toBe('No packages yet. See "How to Use This Cache" above.');
    expect(root.querySelector('gr-stat-card')).toBeNull();
    expect(root.querySelector('gr-metric-chart')).toBeNull();
  });

  it('warns about an inactive cache and hides the nix.conf snippet', () => {
    const root = render(false);
    expect(root.querySelector('[data-testid="inactive-cache"]')?.textContent).toContain('This cache is inactive.');
    expect(root.textContent).not.toContain('How to Use This Cache');
    expect(root.querySelector('#cache-conf')).toBeNull();
    expect(root.querySelector('[data-testid="inactive-cache"] a')).toBeNull();
  });

  it('links editors from the inactive warning to the cache settings', () => {
    const root = render(false, true);
    const link = root.querySelector<HTMLAnchorElement>('[data-testid="inactive-cache"] a');
    expect(link?.textContent).toContain('Open settings');
    expect(link?.getAttribute('href')).toBe('/caches/main/settings');
  });

  it('offers a signed-in user a key for this private cache', () => {
    const root = render(true, false, false, true);
    const link = root.querySelector<HTMLAnchorElement>('[data-testid="create-cache-key"]');
    expect(link?.textContent).toContain('Create key for this cache');
    expect(link?.getAttribute('href')).toBe('/settings/keys?cache=main');
  });

  it('describe the netrc command in the help icon tooltip', () => {
    const root = render(true, false, false, true);
    const field = root.querySelector('#cache-netrc')!.closest('gr-form-field')!;
    const helpLink = field.querySelector('gr-label-help a')!;
    expect(field.querySelector(`#${helpLink.getAttribute('aria-describedby')}`)?.textContent).toContain('cache-scoped key');
    expect(field.querySelector('[slot="hint"]')).toBeNull();
  });
});

describe('CacheDetailComponent traffic cards', () => {
  it('sums the per-minute traffic of the last 60 minutes instead of the current clock hour', () => {
    const point = (time: string, bytes: number, requests: number) => ({ time, bytes, requests });
    const stats = {
      total_packages: 1,
      total_bytes: 1,
      total_nar_bytes: 1,
      storage_minutes: [],
      storage_hours: [],
      storage_days: [],
      storage_weeks: [],
      minutes: [point('2026-11-10T09:58:00', 1024, 2), point('2026-11-10T10:01:00', 2048, 3)],
      hours: [point('2026-11-10T09:00:00', 1024, 2), point('2026-11-10T10:00:00', 2048, 3)],
      days: [],
      weeks: [],
    };
    TestBed.configureTestingModule({
      imports: [CacheDetailComponent],
      providers: [
        provideRouter([]),
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: CachesService, useValue: { getCache: () => NEVER, getCacheStats: () => of(stats), getSubscribers: () => NEVER } },
        {
          provide: ActivatedRoute,
          useValue: {
            snapshot: { paramMap: convertToParamMap({ cache: 'main' }), queryParamMap: convertToParamMap({}) },
            parent: { data: of({ cacheAccess: { cache: { name: 'main', display_name: 'Main', active: true, public: true }, access: { managed: false, canEdit: false, canTrigger: false } } }) },
          },
        },
        { provide: StarsService, useValue: { starred: () => of(false), set: () => of(true) } },
      ],
    });
    const fixture = TestBed.createComponent(CacheDetailComponent);
    fixture.detectChanges();
    const root = fixture.nativeElement as HTMLElement;
    const cards = Object.fromEntries(
      Array.from(root.querySelectorAll('gr-stat-card')).map((c) => [c.querySelector('.stat-label')?.textContent?.trim(), c.querySelector('.stat-value')?.textContent?.trim()]),
    );
    expect(cards['Requests last 60 minutes']).toBe('5');
    expect(cards['Traffic last 60 minutes']).toBe(formatBytes(3072));
  });
});

describe('CacheDetailComponent chart time windows', () => {
  it('independent time window for traffic chart after switch of storage chart to minutes', () => {
    const storagePoint = { time: '2026-11-10T09:58:00', bytes: 1, packages: 1 };
    const trafficPoint = { time: '2026-11-10T09:00:00', bytes: 1, requests: 1 };
    const stats = {
      total_packages: 1,
      total_bytes: 1,
      total_nar_bytes: 1,
      storage_minutes: [storagePoint],
      storage_hours: [storagePoint, storagePoint],
      storage_days: [],
      storage_weeks: [],
      minutes: [trafficPoint],
      hours: [trafficPoint, trafficPoint, trafficPoint],
      days: [],
      weeks: [],
    };
    TestBed.configureTestingModule({
      imports: [CacheDetailComponent],
      providers: [
        provideRouter([]),
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: CachesService, useValue: { getCacheStats: () => of(stats), getSubscribers: () => NEVER } },
        {
          provide: ActivatedRoute,
          useValue: {
            snapshot: { paramMap: convertToParamMap({ cache: 'main' }), queryParamMap: convertToParamMap({}) },
            parent: { data: of({ cacheAccess: { cache: { name: 'main', public: true } } }) },
          },
        },
      ],
    });
    const component = TestBed.createComponent(CacheDetailComponent).componentInstance;
    component.ngOnInit();
    component.setStorageChartTimeWindow('minutes');

    expect(component.storageCategories().length).toBe(1);
    expect(component.trafficCategories().length).toBe(3);
  });
});

describe('CacheDetailComponent header', () => {
  function render(authenticated: boolean, permissions: string[] = [], role: string | null = null, superuser = false) {
    const starred = vi.fn(() => of(true));
    TestBed.configureTestingModule({
      imports: [CacheDetailComponent],
      providers: [
        provideRouter([]),
        provideHttpClient(),
        provideHttpClientTesting(),
        {
          provide: CachesService,
          useValue: {
            getCache: () => NEVER,
            getCacheStats: () => NEVER,
            getUpstreamCaches: () => of([]),
            getSubscribers: () => of({ projects: [{ project: 'acme', project_display_name: 'Acme', mode: 'ReadWrite' }], hidden: 2 }),
            getSubscriptionRequests: () => of([{ project: 'p1' }, { project: 'p2' }]),
          },
        },
        { provide: ActivatedRoute, useValue: { snapshot: { paramMap: convertToParamMap({ cache: 'main' }), queryParamMap: convertToParamMap({}) }, parent: { data: of({ cacheAccess: { cache: { name: 'main', display_name: 'Main', public_key: OWN_KEY, public: true, active: true, permissions, role } } }) } } },
        { provide: AuthService, useValue: { isAuthenticated: () => authenticated, user: () => (authenticated ? { superuser } : null) } },
        { provide: StarsService, useValue: { starred, set: () => of(true) } },
      ],
    });
    const fixture = TestBed.createComponent(CacheDetailComponent);
    fixture.detectChanges();
    return { root: fixture.nativeElement as HTMLElement, starred };
  }

  it('stars the cache from its header', () => {
    const { root, starred } = render(true);
    expect(starred).toHaveBeenCalledWith({ kind: 'cache', cache: 'main' });
    expect(root.querySelector('gr-star-button button')!.getAttribute('aria-pressed')).toBe('true');
  });

  it('shows no star to a guest', () => {
    expect(render(false).root.querySelector('gr-star-button')).toBeNull();
  });

  it('cache members and instance admins get Settings without the Members button, but guests don\'t', () => {
    const headerHrefs = (root: HTMLElement) => Array.from(root.querySelectorAll('[slot="actions"] a[grButton]'), (link) => link.getAttribute('href'));
    const viewerHrefs = headerHrefs(render(true, ['viewCache'], 'View').root);
    expect(viewerHrefs).toContain('/caches/main/settings');
    expect(viewerHrefs.some((href) => href?.includes('/members'))).toBe(false);
    TestBed.resetTestingModule();
    expect(headerHrefs(render(false).root)).not.toContain('/caches/main/settings');
    TestBed.resetTestingModule();
    expect(headerHrefs(render(true, [], null, true).root)).toContain('/caches/main/settings');
  });

  it('show projects that use the cache as links and omit private projects', () => {
    const { root } = render(false);
    const section = root.querySelector('.used-by')!;
    expect(section.querySelector('.row-link')?.getAttribute('href')).toBe('/project/acme');
    expect(section.textContent).toContain('Read & Write');
    expect(section.textContent).not.toContain('private');
    expect(section.textContent).not.toContain('Use with project');
    expect(section.querySelector('a[href="/caches/main/subscriptions"]')).toBeNull();
  });

  it('links a subscription manager to the pending requests with their count', () => {
    const { root } = render(true, ['viewCache', 'manageCacheSubscriptions']);
    const link = root.querySelector('.used-by a[href="/caches/main/subscriptions"]')!;
    expect(link.closest('gr-row')?.textContent).toContain('2 subscription requests pending review');
  });
});

describe('CacheDetailComponent - packages behind a login', () => {
  const upstreamCache = { id: 'u1', display_name: 'Company', kind: 'http', active: true, mode: 'ReadOnly', credential_scheme: 'bearer' };

  function render(cache: object, superuser = false) {
    const getUpstreamCaches = vi.fn(() => of([upstreamCache, { ...upstreamCache, id: 'u2', display_name: 'Open', credential_scheme: null }]));
    TestBed.configureTestingModule({
      imports: [CacheDetailComponent],
      providers: [
        provideRouter([]),
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: CachesService, useValue: { getCache: () => NEVER, getCacheStats: () => NEVER, getSubscribers: () => NEVER, getUpstreamCaches } },
        { provide: AuthService, useValue: { isAuthenticated: () => true, user: () => ({ superuser }) } },
        {
          provide: ActivatedRoute,
          useValue: {
            snapshot: { paramMap: convertToParamMap({ cache: 'main' }), queryParamMap: convertToParamMap({}) },
            parent: { data: of({ cacheAccess: { cache: { name: 'main', display_name: 'Main', active: true, pull_through: true, permissions: [], ...cache } } }) },
          },
        },
        { provide: StarsService, useValue: { starred: () => of(false), set: () => of(true) } },
      ],
    });
    const fixture = TestBed.createComponent(CacheDetailComponent);
    fixture.detectChanges();
    const warning = (fixture.nativeElement as HTMLElement).querySelector('[data-testid="login-bypass-warning"]');
    return { getUpstreamCaches, warning, text: warning?.textContent?.replace(/\s+/g, ' ').trim() };
  }

  it('names the upstream caches with a login on the public cache', () => {
    const { warning, text } = render({ public: true, permissions: ['viewCache', 'manageUpstreamCaches'] });
    expect(text).toContain('Anyone can download packages through this public cache from upstream caches that need a login: Company');
    expect(text).not.toContain('Open,');
    expect(warning?.querySelector('a')?.getAttribute('href')).toBe('/caches/main/upstream-caches');
  });

  it('shows a reader the warning without a link to the settings', () => {
    expect(render({ public: true, permissions: ['viewCache'] }).warning?.querySelector('a')).toBeNull();
  });

  it('warns an instance admin without a role on the cache', () => {
    expect(render({ public: true }, true).text).toContain('Company');
  });

  it('asks nothing for a visitor without a role', () => {
    const { getUpstreamCaches, warning } = render({ public: true });
    expect(getUpstreamCaches).not.toHaveBeenCalled();
    expect(warning).toBeNull();
  });

  it('names on a private cache the public caches that pass its packages on', () => {
    const { warning, text } = render({ public: false, permissions: ['viewCache'], public_caches_using_login: [{ name: 'open', display_name: 'Open Cache' }] });
    expect(text).toContain('This cache is private, but anyone can download its packages through the public cache Open Cache.');
    expect(warning?.querySelector('a')?.getAttribute('href')).toBe('/caches/open');
  });
});
