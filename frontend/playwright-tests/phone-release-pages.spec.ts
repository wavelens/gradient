/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { expect, test, type Locator, type Page } from '@playwright/test';
import type { CustomerPage, LicenseLookupAnswer, OpenQuestion, ProductResponse, PublishedSbomRelease, ReleaseSbomResponse, ReleaseState, ReleaseSummary, SaveAnswersResponse, SbomComparisonReply, SbomPackageDetails, SbomPreview, TaskProductsResponse } from '../src/app/core/models/api.generated';

const releasesPath = '/project/stateproject/task/statetask/releases';

function buildFailedRelease(id: string, version: string, state: ReleaseState): ReleaseSummary {
  return {
    id,
    product: 'gateway',
    version,
    evaluation: 'evaluation',
    packages: ['packages.x86_64-linux.gateway'],
    reading_newer_build: false,
    state,
    changed_since_published: false,
    uses_older_tag_build: false,
  };
}

const releases = [
  buildFailedRelease('damaged', '2.1.0', { type: 'failed', failure: 'ReadingError', message: 'The archive is damaged.' }),
  buildFailedRelease('unbuilt', '2.0.0', { type: 'failed', failure: 'NotBuilt', message: 'gateway was not built' }),
  { ...buildFailedRelease('next', '', { type: 'no_finished_build' }), version: null, evaluation: null },
];
const packageIds = Array.from({ length: 60 }, (_, index) => `package-${String(index).padStart(2, '0')}@1.0.0`);
const buildOpenQuestion = (id: string, overrides: Partial<OpenQuestion>): OpenQuestion => ({
  package: id,
  kind: { type: 'missing_license' },
  field: 'license',
  question: null,
  file: null,
  has_lock_file: false,
  suggestions: [{ value: 'MIT', found_in: 'LICENSE', confidence: 0.9, invalid_spdx_expression: false }],
  suggestions_differ: false,
  other_package_ids: [],
  same_license_file: [],
  missing_dependency_names: [],
  release_scope: { type: 'all_products' },
  ...overrides,
});
const longLicenses = ['LicenseRef-BuildingAutomationControllerCommercialLicense', 'L'.repeat(68)];
const openQuestions = [
  ...packageIds.map((id, index) => buildOpenQuestion(id, index ? {} : { suggestions: [] })),
  ...packageIds.map((id) => buildOpenQuestion(id, { kind: { type: 'missing_creator' }, field: 'creator', suggestions: [] })),
];
const readySbomReleaseWithOpenQuestions = buildFailedRelease('ready', '2.2.0', { type: 'ready', open_questions: openQuestions.length, open_questions_can_change: false, all_packages_known: true });
const sbomPage: ReleaseSbomResponse = {
  state: readySbomReleaseWithOpenQuestions.state,
  evaluation: 'evaluation',
  change_key: 'change',
  packages_being_read: false,
  product_license: null,
  totals: { licenses: { done: 0, total: 60 }, creators: { done: 0, total: 60 }, contents: { done: 60, total: 60 } },
  licenses: longLicenses.map((expression) => ({ expression, packages: 1 })),
  questions: openQuestions,
  roots: [],
  packages: packageIds.map((id) => ({
    id,
    name: id.split('@')[0],
    version: '1.0.0',
    license: null,
    creator: null,
    depends_on: [],
    question_count: 2,
    delivered: true,
    from_product_settings: false,
    license_lookup_available: true,
    dependencies_unknown: false,
    lacks_cpe_and_registry: false,
  })),
  unread_lock_files: [],
  release_scope: { type: 'this_release_and_later' },
  releases_by_version: [],
  license_lookup_host: 'api.deps.dev',
};
const product: ProductResponse = {
  id: 'gateway',
  name: 'gateway firmware for the central building automation',
  customer_url: '',
  packages: ['packages.x86_64-linux.gateway'],
  tag_patterns: [],
  publish_only_when_complete: false,
  attach_to_git_host_release: false,
  public_page: false,
  has_published_sbom: false,
  managed: false,
  builds_tags: true,
  next_release_branch: 'main',
  builds_next_release_branch: false,
  receives_git_host_events: true,
  releases,
  more_releases: false,
};
const products: TaskProductsResponse = { building_tags: [], products: [product] };

function distanceFromViewportTop(element: Locator): Promise<number> {
  return element.evaluate((node) => Math.round(node.getBoundingClientRect().top));
}

function fitsWindowWidth(page: Page): Promise<boolean> {
  return page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth);
}

async function readBox(element: Locator) {
  const box = (await element.boundingBox())!;
  return { ...box, right: box.x + box.width, bottom: box.y + box.height, middle: box.y + box.height / 2 };
}

test.use({ viewport: { width: 375, height: 812 }, hasTouch: true });

// There is a call limit per account on the server. Tests in this file reuse the replies, and the other files have enough calls left.
const cachedReplies = new Map<string, Buffer>();

test.beforeEach(async ({ page }) => {
  await page.route('**/api/v1/**', async (route) => {
    const url = route.request().url();
    if (route.request().method() !== 'GET') return route.fallback();
    if (!cachedReplies.has(url)) {
      const response = await route.fetch();
      if (!response.ok()) return route.fulfill({ response });
      cachedReplies.set(url, await response.body());
    }
    await route.fulfill({ contentType: 'application/json', body: cachedReplies.get(url) });
  });
  await page.route('**/api/v1/tasks/*/*/products', (route) => route.fulfill({ json: { error: false, message: products } }));
  await page.route('**/api/v1/tasks/*/*/details', async (route) => {
    const response = await route.fetch();
    const { message } = await response.json();
    await route.fulfill({ response, json: { error: false, message: { ...message, managed: false } } });
  });
});

test.afterEach(({ page }) => page.unrouteAll({ behavior: 'ignoreErrors' }));

test.describe('SBOM page', () => {
  test.beforeEach(async ({ page }) => {
    await page.route('**/api/v1/releases/ready', (route) => route.fulfill({ json: { error: false, message: readySbomReleaseWithOpenQuestions } }));
    await page.route('**/api/v1/releases/ready/sbom', (route) => route.fulfill({ json: { error: false, message: sbomPage } }));
    await page.goto(`${releasesPath}/${product.id}/ready`);
  });

  test('the heading, the count and the button of a long group stay visible while the list scrolls', async ({ page }) => {
    const group = page.getByRole('region', { name: 'Missing license' });
    await group.getByRole('button', { name: 'Show all 60' }).tap();
    await group.getByRole('button', { name: 'package-30' }).evaluate((row) => row.scrollIntoView({ block: 'center' }));

    await expect.poll(() => distanceFromViewportTop(group.locator('header'))).toBe(0);
    await expect(group.getByRole('heading', { name: 'Missing license 60' })).toBeInViewport({ ratio: 1 });
    await expect(group.getByRole('button', { name: 'Accept 59 suggestions' })).toBeInViewport({ ratio: 1 });
  });

  test('a long group that collapses leaves its pressed heading in view', async ({ page }) => {
    const group = page.getByRole('region', { name: 'Missing license' });
    await group.getByRole('button', { name: 'Show all 60' }).tap();
    await page.getByRole('region', { name: 'Missing creator' }).getByRole('button', { name: 'Show all 60' }).tap();
    await group.getByRole('button', { name: 'package-30' }).evaluate((row) => row.scrollIntoView({ block: 'center' }));

    const heading = group.getByRole('button', { name: 'Missing license 60' });
    await heading.tap();
    await expect(heading).toHaveAttribute('aria-expanded', 'false');
    await expect(heading).toBeFocused();
    await expect(heading).toBeInViewport({ ratio: 1 });
  });

  for (const width of [375, 768]) {
    test(`the arrow up key shows the whole next row below the heading of its group at ${width} px`, async ({ page }) => {
      await page.setViewportSize({ width, height: 812 });
      const group = page.getByRole('region', { name: 'Missing license' });
      await expect(group.getByRole('button', { name: 'Look up public packages' })).toBeVisible();
      if (width === 375) await group.getByRole('button', { name: 'Show all 60' }).tap();
      await group.getByRole('button', { name: 'package-40' }).focus();
      for (let index = 39; index >= 20; index--) {
        await page.keyboard.press('ArrowUp');
        const row = group.getByRole('button', { name: `package-${index}` });
        await expect(row).toBeFocused();
        const headingRowGap = await group.evaluate((element) => document.activeElement!.getBoundingClientRect().top - element.querySelector('header')!.getBoundingClientRect().bottom);
        expect(headingRowGap).toBeGreaterThanOrEqual(-1);
      }
    });
  }

  for (const width of [375, 390, 768, 1440]) {
    test(`the download menu shares an edge with its button and keeps the margin of the page at ${width} px`, async ({ page }) => {
      await page.setViewportSize({ width, height: 812 });
      const button = page.getByRole('button', { name: 'Download', exact: true });
      await button.click();
      await page.locator('.gr-menu-panel').evaluate((panel) => Promise.all(panel.getAnimations().map(({ finished }) => finished)));
      const menuBox = (await page.getByRole('menu').boundingBox())!;
      const buttonBox = (await button.boundingBox())!;
      const distances = [menuBox.x - buttonBox.x, menuBox.x + menuBox.width - buttonBox.x - buttonBox.width].map(Math.abs);
      expect(Math.min(...distances)).toBeLessThanOrEqual(1);
      expect(menuBox.x).toBeGreaterThanOrEqual(16);
      expect(menuBox.x + menuBox.width).toBeLessThanOrEqual(width - 16);
    });
  }

  test('the progress above the list is compact and the checkboxes of the list are easy to tap', async ({ page }) => {
    const progress = (await page.locator('app-release-sbom-progress-bars').boundingBox())!;
    const list = (await page.locator('app-open-question-list').boundingBox())!;
    expect(progress.height).toBeLessThanOrEqual(90);
    expect(progress.y + progress.height).toBeLessThanOrEqual(list.y);

    for (const name of ['Missing license', 'package-00']) {
      const checkbox = page.getByRole('checkbox', { name }).first();
      const row = (await checkbox.locator('xpath=ancestor::label').boundingBox())!;
      expect(row.height).toBeGreaterThanOrEqual(40);
      expect(row.width).toBeGreaterThanOrEqual(40);
      await page.touchscreen.tap(row.x + 3, row.y + 3);
      await expect(checkbox).toBeChecked();
      await page.touchscreen.tap(row.x + 3, row.y + 3);
      await expect(checkbox).not.toBeChecked();
    }
  });

  for (const width of [375, 768, 1440]) {
    test(`no row moves and no button changes its place after a tick at ${width} px`, async ({ page }) => {
      const lockFiles = ([['go.sum', 'lock_file_too_large'], ['docs/yarn.lock', 'subfolder_lock_file_lists_program'], ['tests/yarn.lock', 'subfolder_lock_file_lists_program']] as const).map(([file, type]) =>
        buildOpenQuestion(packageIds[0], { kind: { type }, field: 'contents', question: `lock-file:${file}`, file, suggestions: [] }));
      const versions = [2, 3].map((index) => buildOpenQuestion(packageIds[index], { kind: { type: 'missing_version' }, field: 'version', suggestions: [] }));
      const questions = [...openQuestions, ...lockFiles, ...versions];
      await page.route('**/api/v1/releases/ready/sbom', (route) => route.fulfill({ json: { error: false, message: { ...sbomPage, questions } } }));
      await page.setViewportSize({ width, height: 900 });
      await page.reload();
      for (const [name, otherButtons] of [['Missing license', 2], ['Missing creator', 1], ['Unknown contents', 0], ['Missing version', 0]] as const) {
        const group = page.getByRole('region', { name });
        const ticks = group.getByRole('listitem').getByRole('checkbox');
        const same = group.getByRole('button', { name: 'Answer selected' });
        const buttons = group.locator('.actions button[grButton]');
        const selectAll = group.getByRole('checkbox', { name: `Select all of ${name}` });
        await group.evaluate((element) => element.scrollIntoView());
        await expect(buttons).toHaveCount(otherButtons + 1);
        const readPlaces = () => group.evaluate((element) => {
          const checkboxes = [...element.querySelectorAll('li input[type="checkbox"]')].slice(0, 2);
          return [...element.querySelectorAll('.actions button[grButton]'), ...checkboxes].map((part) => {
            const { x, y, width: boxWidth, height } = part.getBoundingClientRect();
            return [x, y, boxWidth, height].map(Math.round);
          });
        });
        const before = await readPlaces();
        expect(before.filter(([, , boxWidth, height]) => boxWidth && height)).toHaveLength(otherButtons + 3);
        for (const [index, isEnabled] of [false, true].entries()) {
          await ticks.nth(index).tap();
          await expect(same).toBeEnabled({ enabled: isEnabled });
          if (!isEnabled) await expect(selectAll).toBeChecked({ indeterminate: true });
          expect(await readPlaces()).toEqual(before);
        }
        await selectAll.tap();
        await expect(ticks.last()).toBeChecked({ checked: await selectAll.isChecked() });
        expect(await readPlaces()).toEqual(before);
        if (name === 'Unknown contents') {
          await expect(same).toHaveAccessibleName('Answer selected, 3 questions');
          await same.tap();
          await expect(page.getByText('1 lock file and 2 lock files in subfolders have no common answer.')).toBeVisible();
          expect(await readPlaces()).toEqual(before);
        }
      }
      expect(await fitsWindowWidth(page)).toBe(true);
    });
  }

  test('a click with Shift and Shift+Space tick all rows of a range and select no text', async ({ page }) => {
    await page.setViewportSize({ width: 1440, height: 900 });
    const group = page.getByRole('region', { name: 'Missing license' });
    const same = group.getByRole('button', { name: 'Answer selected' });
    const tick = (name: string) => group.getByRole('checkbox', { name });
    const readSelectedText = () => page.evaluate(() => getSelection()!.toString());
    await page.getByText('Creators', { exact: true }).dblclick();
    await tick('package-02').locator('..').click({ modifiers: ['Shift'], position: { x: 4, y: 6 } });
    await expect(tick('package-02')).toBeChecked();
    expect(await readSelectedText()).toBe('Creators');
    await page.mouse.wheel(0, 2000);
    await tick('package-40').click({ modifiers: ['Shift'] });
    await expect(same).toHaveAccessibleName('Answer selected, 39 questions');
    expect(['', 'Creators']).toContain(await readSelectedText());

    await tick('package-42').focus();
    await page.keyboard.press('Shift+Space');
    await expect(same).toHaveAccessibleName('Answer selected, 41 questions');
    await expect(tick('package-41')).toBeChecked();
  });

  test('a tab that does not fit fades at the edge and moves into view when selected', async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 812 });
    const tabs = page.getByRole('tablist', { name: 'SBOM' });
    expect(await tabs.evaluate((row) => getComputedStyle(row).maskImage)).toContain('linear-gradient');
    await tabs.getByRole('tab', { name: 'Published versions' }).tap();
    await expect(tabs.getByRole('tab', { name: 'Published versions' })).toBeInViewport({ ratio: 1 });
  });

  test('all tabs fit and the status and all title actions share one line from the left to the right edge', async ({ page }) => {
    const tabs = page.getByRole('tablist', { name: 'SBOM' });
    expect(await tabs.evaluate((row) => row.scrollWidth <= row.clientWidth)).toBe(true);
    const main = await readBox(page.locator('app-release-sbom-progress-bars'));
    const status = await readBox(page.locator('gr-status-badge[slot=after-title]'));
    const actions = await Promise.all(['Download', 'Publish', /^Actions for/].map((name) => readBox(page.getByRole('button', { name, exact: true }))));
    expect(status.x).toBe(main.x);
    expect(actions.at(-1)!.right).toBe(main.right);
    for (const action of actions) expect(Math.abs(action.middle - status.middle)).toBeLessThanOrEqual(1);
  });

  test('the list starts soon after the title', async ({ page }) => {
    await expect(page.locator('app-open-question-list')).toBeVisible();
    const heading = await readBox(page.getByRole('heading', { level: 1 }));
    const list = await readBox(page.locator('app-open-question-list'));
    expect(list.y - heading.bottom).toBeLessThanOrEqual(180);
  });

  test('an opened question has only one line with the way back and the title above it', async ({ page }) => {
    const group = page.getByRole('region', { name: 'Missing license' });
    await group.getByRole('button', { name: 'Show all 60' }).tap();
    await group.getByRole('button', { name: 'package-50' }).tap();

    const back = page.getByRole('button', { name: 'All questions' });
    await expect(back).toBeInViewport({ ratio: 1 });
    await expect(page.getByRole('heading', { name: 'License of package-50' })).toBeInViewport({ ratio: 1 });
    await expect(page.getByRole('tablist', { name: 'SBOM' })).toBeHidden();
    await expect(page.getByRole('button', { name: 'Publish', exact: true })).toBeHidden();
    const heading = page.getByRole('heading', { level: 1 });
    expect(Math.abs((await readBox(heading)).middle - (await readBox(back)).middle)).toBeLessThanOrEqual(1);
    await expect(heading.locator('span').last()).toBeInViewport({ ratio: 1 });
    expect((await readBox(page.locator('.opened-entry'))).y - (await readBox(back)).y).toBeLessThanOrEqual(56);

    await back.tap();
    await expect(group.getByRole('button', { name: 'package-50' })).toBeFocused();
    await expect(group.getByRole('button', { name: 'package-50' })).toBeInViewport({ ratio: 1 });
  });

  for (const width of [768, 1440]) {
    test(`the question ends with its content and the progress is one line above both cards at ${width} px`, async ({ page }) => {
      await page.setViewportSize({ width, height: 900 });
      const [progress, list, question] = await Promise.all(['app-release-sbom-progress-bars', 'gr-list-detail-layout > .list', '.opened-entry'].map((selector) => readBox(page.locator(selector))));
      const lastContent = await readBox(page.locator('.opened-entry app-package-question-step > *').last());
      expect(question.bottom - lastContent.bottom).toBeLessThanOrEqual(lastContent.x - question.x);
      expect(question.bottom).toBeLessThan(list.bottom);
      expect(progress.height).toBeLessThanOrEqual(40);
      expect(progress.bottom).toBeLessThanOrEqual(list.y);
      expect([progress.x, progress.right]).toEqual([list.x, question.right]);
    });
  }

  for (const width of [320, 375, 768, 1440]) {
    test(`the three progress bars have the same height on the page and start with their labels at ${width} px`, async ({ page }) => {
      const totals = { licenses: { done: 5001, total: 5001 }, creators: { done: 1, total: 5001 }, contents: { done: 5001, total: 5001 } };
      await page.route('**/api/v1/releases/ready/sbom', (route) => route.fulfill({ json: { error: false, message: { ...sbomPage, totals } } }));
      await page.setViewportSize({ width, height: 812 });
      await page.reload();
      const bars = page.locator('app-release-sbom-progress-bars gr-segmented-bar');
      await expect(bars).toHaveCount(3);
      const edges = (locator: Locator) => locator.evaluateAll((all) => all.map((element) => element.getBoundingClientRect()).map(({ left, top }) => ({ left, top })));
      const barEdges = await edges(bars);
      expect(new Set(barEdges.map(({ top }) => top)).size).toBe(1);
      const labelEdges = await edges(page.locator('app-release-sbom-progress-bars .label'));
      expect(labelEdges.map(({ left }) => left)).toEqual(barEdges.map(({ left }) => left));
    });
  }

  test('the warning about stopped updates keeps a distance to the opened question', async ({ page }) => {
    await page.routeWebSocket(/\/live/, (socket) => socket.close({ code: 1008 }));
    await page.reload();
    await page.getByRole('region', { name: 'Missing license' }).getByRole('button', { name: 'package-01' }).tap();
    const warning = await readBox(page.locator('gr-updates-stopped-warning'));
    const question = await readBox(page.locator('.opened-entry'));
    expect(question.y - warning.bottom).toBe(16);
  });

  test('a save leaves the page where it is while the page header is out of view', async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 480 });
    const reply: SaveAnswersResponse = {
      answer_group_id: 'group',
      sbom: { ...sbomPage, change_key: 'next', questions: openQuestions.filter((question) => question !== openQuestions[1]), packages: [], all_packages_returned: false, removed_packages: [] },
    };
    await page.route('**/api/v1/releases/ready/answers', (route) => route.fulfill({ json: { error: false, message: route.request().method() === 'POST' ? reply : [] } }));
    await page.getByRole('button', { name: 'package-01' }).first().tap();
    const save = page.getByRole('button', { name: 'Save and next' });
    const back = page.getByRole('button', { name: 'All questions' });
    await back.evaluate((button) => window.scrollBy(0, button.getBoundingClientRect().bottom + 8));
    await expect(back).not.toBeInViewport();
    await expect(page.getByRole('heading', { name: 'License of package-01' })).toBeInViewport();
    await expect(save).toBeInViewport({ ratio: 1 });
    const position = await page.evaluate(() => window.scrollY);
    await save.tap();
    await expect(page.getByRole('heading', { name: 'License of package-02' })).toBeVisible();
    await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    expect(await page.evaluate(() => window.scrollY)).toBe(position);
  });

  for (const width of [375, 768, 1440]) {
    test(`one form answers the library questions of several programs with only the libraries of each program at ${width} px`, async ({ page }) => {
      const programs = [['musl-static-1.2.5'], ['libcap-static-2.76', 'musl-static-1.2.5'], ['libusb-static-1.0.27']];
      const questions = programs.map((libraries, index) =>
        buildOpenQuestion(packageIds[index], { kind: { type: 'static_libraries_linked', libraries, unreadable_libraries: [] }, field: 'contents', question: 'static-libraries', suggestions: [] }),
      );
      const reply: SaveAnswersResponse = {
        answer_group_id: 'group',
        sbom: { ...sbomPage, change_key: 'next', questions: [], packages: [], all_packages_returned: false, removed_packages: [] },
      };
      await page.route('**/api/v1/releases/ready/sbom', (route) => route.fulfill({ json: { error: false, message: { ...sbomPage, questions } } }));
      await page.route('**/api/v1/releases/ready/answers', (route) => route.fulfill({ json: { error: false, message: route.request().method() === 'POST' ? reply : [] } }));
      await page.setViewportSize({ width, height: 812 });
      await page.reload();
      const group = page.getByRole('region', { name: 'Libraries inside programs' });
      await expect(group.getByRole('button', { name: /^Accept/ })).toHaveCount(0);
      await group.getByRole('checkbox', { name: 'Select all of Libraries inside programs' }).check();
      await page.getByRole('button', { name: 'Answer selected, 3 questions' }).tap();

      const step = page.locator('app-package-question-step');
      const libraries = step.locator('gr-checkbox');
      await expect(libraries).toHaveText(['libcap-static-2.76', 'libusb-static-1.0.27', 'musl-static-1.2.5']);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
      for (const name of ['libusb-static-1.0.27', 'musl-static-1.2.5']) await step.getByRole('checkbox', { name }).check();
      const request = page.waitForRequest((sent) => sent.method() === 'POST' && sent.url().endsWith('/releases/ready/answers'));
      await step.getByRole('button', { name: /^Save/ }).tap();
      const { answers } = (await request).postDataJSON();
      expect(answers.map(({ package: id, value }: { package: string; value: unknown }) => [id, value])).toEqual([
        [packageIds[0], { libraries: ['musl-static-1.2.5'] }],
        [packageIds[1], { libraries: ['musl-static-1.2.5'] }],
        [packageIds[2], { libraries: ['libusb-static-1.0.27'] }],
      ]);
    });
  }

  for (const width of [375, 768, 1440]) {
    test(`a creator question names the source repository, the package page and the releases of the answer at ${width} px`, async ({ page }) => {
      const id = packageIds[1];
      const question = buildOpenQuestion(id, {
        kind: { type: 'missing_creator' }, field: 'creator', suggestions: [], release_scope: { type: 'this_release_and_later', below_version: '3.0.0-for-the-building-automation' },
      });
      const details: SbomPackageDetails = {
        id, name: { value: 'package-01', source: { type: 'derivation' } }, store_paths: [], files: [], file_count: 0, path_from_product: [id], depends_on: [], delivered: true,
        license_files: [], answers: [], release_scope: question.release_scope, registry_page: { registry: 'crates.io', address: 'https://crates.io/crates/package-01/1.0.0' },
      };
      const found: LicenseLookupAnswer = {
        package: id, license: null, creator: 'building-automation-controllers <https://github.com/building-automation-controllers>',
        creator_repository: 'github.com/building-automation-controllers/package-01-for-the-central-controller', retryable: false,
      };
      await page.route('**/api/v1/releases/ready/sbom', (route) => route.fulfill({ json: { error: false, message: { ...sbomPage, questions: [question] } } }));
      await page.route('**/api/v1/releases/ready/packages?*', (route) => route.fulfill({ json: { error: false, message: details } }));
      await page.route('**/api/v1/releases/ready/license-lookup', (route) => route.fulfill({ json: { error: false, message: [found] } }));
      await page.setViewportSize({ width, height: 812 });
      await page.reload();
      await page.getByRole('button', { name: 'Look up public packages' }).tap();
      await page.getByRole('region', { name: 'Missing creator' }).getByRole('button', { name: 'package-01' }).tap();

      const step = page.locator('app-package-question-step');
      await expect(step.getByText(`source repository ${found.creator_repository}`)).toBeVisible();
      await expect(step.getByRole('link', { name: 'Package page on crates.io' })).toHaveAttribute('href', details.registry_page!.address);
      const scope = step.getByText('This release and later versions below 3.0.0-for-the-building-automation');
      await scope.scrollIntoViewIfNeeded();
      await expect(scope).toBeInViewport({ ratio: 0.99 });
      expect((await readBox(scope)).right).toBeLessThanOrEqual((await readBox(step)).right);
      expect(await fitsWindowWidth(page)).toBe(true);
    });

    test(`the summary of a chosen SBOM is shown before the save at ${width} px`, async ({ page }) => {
      const question = buildOpenQuestion(packageIds[1], { kind: { type: 'program_without_package_list' }, field: 'contents', suggestions: [] });
      const preview: SbomPreview = { product_name: 'firmware-of-the-radio-module-for-the-central-building-automation', product_version: '4.12.0', package_count: 128 };
      await page.route('**/api/v1/releases/ready/sbom', (route) => route.fulfill({ json: { error: false, message: { ...sbomPage, questions: [question] } } }));
      await page.route('**/api/v1/releases/ready/uploaded-contents/preview', (route) => route.fulfill({ json: { error: false, message: preview } }));
      await page.setViewportSize({ width, height: 812 });
      await page.reload();
      await page.getByRole('region', { name: 'Unknown contents' }).getByRole('button', { name: 'package-01' }).tap();
      const step = page.locator('app-package-question-step');
      await step.getByRole('radio', { name: 'Upload an SBOM' }).check();
      await step.locator('input[type=file]').setInputFiles({ name: 'radio-module.cdx.json', mimeType: 'application/json', buffer: Buffer.from('{}') });
      const summary = step.getByRole('status').filter({ hasText: `${preview.product_name} 4.12.0, 128 packages` });
      await expect(summary).toBeInViewport({ ratio: 0.99 });
      expect((await readBox(summary)).right).toBeLessThanOrEqual((await readBox(step)).right);
      expect(await fitsWindowWidth(page)).toBe(true);
    });

    test(`the publish dialog lists the changes since the last SBOM without sideways scrolling at ${width} px`, async ({ page }) => {
      const longName = 'building-automation-controller-protocol-definitions';
      const comparison: SbomComparisonReply = {
        compared_with: { version: '2.1.0', document_version: 3 },
        changes: {
          added: [{ name: longName, version: '1.5.6-unstable-2026-12-12' }], added_count: 131, removed: [{ name: 'zlib', version: '1.3' }], removed_count: 3,
          changed: [{ name: longName, version: '2.0.0', values: [{ field: 'license', before: 'MIT', after: longLicenses[0] }, { field: 'purl', before: null, after: `pkg:generic/${longName}@2.0.0-unstable-2026-12-12` }], files: { added: 2, removed: 0, changed: 1 } }], changed_count: 12,
          packages_by_change: [{ field: 'license', change: 'changed', count: 9 }, { field: 'purl', change: 'added', count: 1 }, { field: 'files', change: 'changed', count: 2 }], license_texts_changed: false,
        },
      };
      await page.route('**/api/v1/releases/ready/sbom/changes', (route) => route.fulfill({ json: { error: false, message: comparison } }));
      await page.setViewportSize({ width, height: 812 });
      await page.getByRole('button', { name: 'Publish', exact: true }).tap();
      const dialog = page.getByRole('dialog', { name: 'Publish SBOM' });
      const row = dialog.getByText('Changes since 2.1.0: 131 added, 3 removed, 12 changed');
      await row.tap();
      await expect(dialog.getByText(longName).first()).toBeVisible();
      await row.scrollIntoViewIfNeeded();
      const sideways = await dialog.evaluate((root) =>
        [root, ...root.querySelectorAll('*')].filter((element) => element.scrollWidth > element.clientWidth + 1 && ['auto', 'scroll'].includes(getComputedStyle(element).overflowX)).length);
      expect(sideways).toBe(0);
      const box = await readBox(dialog);
      expect(box.x).toBeGreaterThanOrEqual(0);
      expect(box.right).toBeLessThanOrEqual(width);
      expect(await fitsWindowWidth(page)).toBe(true);
    });
  }

  test('a tap on Undo works after a save of a long license', async ({ page }) => {
    const saved = buildOpenQuestion(packageIds[1], { suggestions: [{ value: longLicenses[1], found_in: 'LICENSE', confidence: 0.9, invalid_spdx_expression: false }] });
    const questions = openQuestions.map((question, index) => (index === 1 ? saved : question));
    const reply: SaveAnswersResponse = {
      answer_group_id: 'group',
      sbom: { ...sbomPage, change_key: 'next', questions: questions.filter((question) => question !== saved), packages: [], all_packages_returned: false, removed_packages: [] },
    };
    await page.route('**/api/v1/releases/ready/sbom', (route) => route.fulfill({ json: { error: false, message: { ...sbomPage, questions } } }));
    await page.route('**/api/v1/releases/ready/answers', (route) => route.fulfill({ json: { error: false, message: route.request().method() === 'POST' ? reply : [] } }));
    await page.reload();
    await page.getByRole('button', { name: 'package-01' }).first().tap();
    await page.getByRole('button', { name: 'Save and next' }).tap();
    const undo = page.getByRole('button', { name: 'Undo', exact: true });
    await expect(undo).toBeInViewport({ ratio: 1 });
    const undoRequest = page.waitForRequest('**/api/v1/releases/ready/answers/group/undo');
    await undo.tap();
    await undoRequest;
  });

  test('long license names stay inside the filter and every license is easy to tap', async ({ page }) => {
    await page.getByRole('tab', { name: 'All packages' }).tap();
    const filter = (await page.locator('app-license-package-filter').boundingBox())!;
    for (const name of ['All 62', ...longLicenses, 'No license']) {
      const license = (await page.getByRole('tab', { name }).boundingBox())!;
      expect(license.x + license.width).toBeLessThanOrEqual(filter.x + filter.width - 16);
      expect(license.height).toBeGreaterThanOrEqual(40);
    }
  });

  test('the title wraps a long product name to two lines, shows the whole version and is larger on a wide window', async ({ page }) => {
    const parts = page.getByRole('heading', { level: 1, name: '2.2.0' }).locator('span');
    const name = parts.first();
    const version = parts.last();
    const isCut = (part: Locator) => part.evaluate((element) => element.scrollWidth > element.clientWidth || element.scrollHeight > element.clientHeight + 1);
    await expect(version).toHaveText('2.2.0');
    await expect(version).toBeInViewport({ ratio: 1 });
    expect(await isCut(version)).toBe(false);
    const lines = () => name.evaluate((element) => Math.round(element.clientHeight / parseFloat(getComputedStyle(element).lineHeight)));
    expect(await lines()).toBe(2);
    expect(await isCut(name)).toBe(true);
    await expect(name).toHaveCSS('font-size', '24px');
    await page.setViewportSize({ width: 1440, height: 900 });
    expect(await isCut(name)).toBe(false);
    await expect(name).toHaveCSS('font-size', '32px');
  });
});

test('a tap on a button that fixes a release starts the fix and does not open the release', async ({ page }) => {
  await page.route('**/api/v1/releases/damaged/collect', (route) =>
    route.fulfill({ json: { error: false, message: { ...releases[0], state: { type: 'reading', done: 0, total: 1 } } } }),
  );
  await page.goto(releasesPath);

  await page.getByRole('button', { name: 'Use another build' }).tap();
  const dialog = page.getByRole('dialog', { name: 'Use another build' });
  await expect(dialog).toBeVisible();
  await expect(page).toHaveURL(releasesPath);
  await dialog.getByRole('button', { name: 'Cancel' }).tap();

  await page.getByRole('button', { name: 'Try again' }).tap();
  await expect(page.getByText('0 of 1 package')).toBeVisible();
  await expect(page).toHaveURL(releasesPath);

  await page.getByRole('link', { name: 'Add trigger' }).tap();
  await expect(page).toHaveURL(/\/triggers/);
  await expect(page.getByRole('dialog', { name: 'New Trigger' })).toBeVisible();
});

for (const width of [320, 375, 768, 1440]) {
  test(`the customer page has one left edge from the manufacturer to the footer and one line of files per release at ${width} px`, async ({ page }) => {
    const buildPublished = (version: string, document_version: number, overrides: Partial<PublishedSbomRelease> = {}): PublishedSbomRelease => ({
      id: version, version, document_version, published_at: '2026-12-12T12:00:00Z', complete: true, open_questions: 0, unknown_dependency_package_count: 0, reason: null,
      cyclonedx_signature: 'c2ln', spdx_signature: 'c2ln', public_key: 'acme:a2V5', ...overrides,
    });
    const incomplete = buildPublished('2.2.0-for-the-customer', 2, { complete: false, open_questions: 3, reason: 'Three firmware blobs of the radio module have no known license. The supplier has been asked.' });
    const unsigned = buildPublished('2.1.0', 1, { cyclonedx_signature: null, spdx_signature: null, public_key: null });
    const customerPage: CustomerPage = {
      product: product.name, company: 'Acme GmbH', security_contact: 'https://acme.example/.well-known/security.txt',
      releases: [buildPublished('2.3.0', 1), incomplete, unsigned, buildPublished('2.0.0', 1)], more_releases: false,
    };
    await page.route('**/api/v1/published-sboms/*', (route) => route.fulfill({ json: { error: false, message: customerPage } }));
    await page.setViewportSize({ width, height: 812 });
    await page.goto('/sbom/gateway');
    const parts = [page.getByText('Acme GmbH'), page.getByRole('heading', { level: 1 }), page.locator('.newest-release'), page.locator('gr-bordered-row-list'), page.getByText('Published with')];
    await expect(parts[3]).toBeVisible();
    const edges = await Promise.all(parts.map(async (part) => (await part.boundingBox())!.x));
    expect(new Set(edges).size).toBe(1);
    const lines = await page.locator('.other-release-files').evaluateAll((all) => all.map((files) => new Set([...files.children].map((file) => file.getBoundingClientRect()).map(({ top, bottom }) => Math.round((top + bottom) / 2))).size));
    if (width > 320) expect(lines).toEqual([1, 1, 1]);
    const statusEdges = await page.locator('.other-release gr-status-badge').evaluateAll((all) => all.map((status) => status.getBoundingClientRect().left));
    expect(statusEdges).toHaveLength(3);
    expect(new Set(statusEdges).size).toBe(1);
    const filePositions = await page.locator('.other-releases').evaluate((list) => {
      const leftOf = (element: Element) => element.getBoundingClientRect().left;
      const texts = [...list.querySelectorAll('.other-release-files .help')].map((text) => leftOf(text) + parseFloat(getComputedStyle(text).paddingLeft));
      return {
        cyclonedx: [...list.querySelectorAll('.other-release-files a:first-of-type')].map(leftOf),
        fromInset: texts.map((left) => left - leftOf(list) - parseFloat(getComputedStyle(list.querySelector('.other-release')!).paddingLeft)),
      };
    });
    expect(new Set(filePositions.cyclonedx).size).toBe(1);
    expect(Math.min(...filePositions.fromInset)).toBeGreaterThanOrEqual(0);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth)).toBe(true);
  });

  test(`rows and title of a product have the same distance to both edges at ${width} px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 812 });
    await page.goto(releasesPath);
    const list = page.locator('gr-bordered-row-list');
    await expect(list.locator('gr-entry-row')).toHaveCount(releases.length);
    const edges = await list.evaluate((card) => {
      const left = [card.querySelector('h2')!, ...card.querySelectorAll('.entry-row__name')].map((element) => element.getBoundingClientRect().left);
      const right = [...card.querySelectorAll('app-release-actions-menu button, .product-actions gr-menu-button button')].map((element) => element.getBoundingClientRect().right);
      return { left, right };
    });
    expect(new Set(edges.left).size).toBe(1);
    expect(edges.right).toHaveLength(releases.filter((release) => release.version).length + 1);
    expect(new Set(edges.right).size).toBe(1);
    const distances = await list.locator('app-release-actions-menu button').evaluateAll((buttons) => buttons.map((menuButton) => {
      const name = menuButton.closest('gr-entry-row')!.querySelector('.entry-row__name')!;
      const button = menuButton.getBoundingClientRect();
      const middleOfFirstLine = name.getBoundingClientRect().top + parseFloat(getComputedStyle(name).lineHeight) / 2;
      return Math.abs(middleOfFirstLine - (button.top + button.bottom) / 2);
    }));
    expect(Math.max(...distances)).toBeLessThanOrEqual(1);
  });

  test(`the status of a product is centred on its name at ${width} px`, async ({ page }) => {
    const release: ReleaseSummary = { ...releases[0], state: { type: 'ready', open_questions: 39, open_questions_can_change: false, all_packages_known: true } };
    await page.route('**/api/v1/tasks/*/*/products', (route) => route.fulfill({ json: { error: false, message: { ...products, products: [{ ...product, name: 'gateway', releases: [release] }] } } }));
    await page.setViewportSize({ width, height: 812 });
    await page.goto(releasesPath);
    const name = await readBox(page.getByRole('heading', { level: 2, name: 'gateway' }));
    const status = await readBox(page.locator('.bordered-row-list__heading gr-status-badge'));
    if (width >= 768) expect(Math.abs(status.middle - name.middle)).toBeLessThanOrEqual(0.5);
    else expect(status.y).toBeGreaterThanOrEqual(name.bottom);
  });

  test(`the status of every release starts at the same edge at ${width} px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 812 });
    await page.goto(releasesPath);
    const statuses = page.locator('gr-entry-row gr-status-badge');
    await expect(statuses).toHaveCount(releases.length);
    const edges = await statuses.evaluateAll((all) => all.map((status) => status.getBoundingClientRect().left));
    expect(new Set(edges).size).toBe(1);
  });
}

for (const width of [375, 768, 1440]) {
  test(`the releases, the SBOM and the product settings start at the same edge at ${width} px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 812 });
    const edges: number[] = [];
    for (const path of ['', `/${product.id}/ready`, `/${product.id}/settings`]) {
      await page.goto(releasesPath + path);
      const heading = page.getByRole('heading', { level: 1 });
      await expect(heading).toBeVisible();
      edges.push((await heading.boundingBox())!.x);
    }
    expect(new Set(edges).size).toBe(1);
  });
}

for (const width of [320, 375]) {
  test(`a long status of a release does not cover its menu icon at ${width} px`, async ({ page }) => {
    const release: ReleaseSummary = { ...releases[0], state: { type: 'ready', open_questions: 245, open_questions_can_change: true, all_packages_known: true } };
    await page.route('**/api/v1/tasks/*/*/products', (route) => route.fulfill({ json: { error: false, message: { ...products, products: [{ ...product, releases: [release] }] } } }));
    await page.setViewportSize({ width, height: 812 });
    await page.goto(releasesPath);
    const row = page.locator('gr-entry-row');
    const status = (await row.locator('gr-status-badge').boundingBox())!;
    const menuIcon = (await row.locator('app-release-actions-menu button .material-symbols-outlined').boundingBox())!;
    expect(status.x + status.width).toBeLessThanOrEqual(menuIcon.x);
    expect(menuIcon.x + menuIcon.width).toBeLessThanOrEqual(width);
  });
}

for (const width of [320, 375]) {
  test(`a long version uses the row up to its menu and the status is below it at ${width} px`, async ({ page }) => {
    const release: ReleaseSummary = { ...releases[0], version: '2027.1.0-with-a-very-long-suffix-for-the-customer-edition', state: { type: 'ready', open_questions: 245, open_questions_can_change: true, all_packages_known: true } };
    await page.route('**/api/v1/tasks/*/*/products', (route) => route.fulfill({ json: { error: false, message: { ...products, products: [{ ...product, releases: [release] }] } } }));
    await page.setViewportSize({ width, height: 812 });
    await page.goto(releasesPath);
    const row = page.locator('gr-entry-row');
    const [name, status, menu] = await Promise.all(['.entry-row__name', 'gr-status-badge', 'app-release-actions-menu button'].map((part) => readBox(row.locator(part))));
    expect(menu.x - name.right).toBe(8);
    expect(name.height).toBeLessThanOrEqual(width === 320 ? 96 : 72);
    expect(status.y).toBeGreaterThanOrEqual(name.bottom);
    expect(status.x).toBe(name.x);
    expect(menu.x - status.right).toBeGreaterThanOrEqual(8);
  });
}

test('the icon of a complete release starts below its version', async ({ page }) => {
  const release: ReleaseSummary = { ...releases[0], state: { type: 'ready', open_questions: 0, open_questions_can_change: false, all_packages_known: true } };
  await page.route('**/api/v1/tasks/*/*/products', (route) => route.fulfill({ json: { error: false, message: { ...products, products: [{ ...product, releases: [release] }] } } }));
  await page.goto(releasesPath);
  const row = page.locator('gr-entry-row');
  const [name, icon] = await Promise.all(['.entry-row__name', 'gr-status-icon'].map((part) => readBox(row.locator(part))));
  expect(icon.x).toBe(name.x);
});

test('a shortened name in the breadcrumb ends right after its ellipsis', async ({ page }) => {
  await page.goto(`${releasesPath}/${product.id}/settings`);
  await expect(page.getByRole('heading', { level: 1, name: 'Product settings' })).toBeVisible();
  const name = page.locator('gr-breadcrumb .breadcrumb-name', { hasText: product.name });
  await expect.poll(() => name.evaluate((element) => element.scrollWidth > element.clientWidth)).toBe(true);
  const image = (await name.screenshot()).toString('base64');
  const emptyColumnsAtTheEnd = await page.evaluate(async (png) => {
    const bitmap = await createImageBitmap(new Blob([Uint8Array.from(atob(png), (character) => character.charCodeAt(0))]));
    const context = new OffscreenCanvas(bitmap.width, bitmap.height).getContext('2d')!;
    context.drawImage(bitmap, 0, 0);
    const isEmpty = (x: number) => {
      const reds = context.getImageData(x, 0, 1, bitmap.height).data.filter((_, index) => index % 4 === 0);
      return Math.max(...reds) - Math.min(...reds) < 40;
    };
    let x = bitmap.width - 1;
    while (x > 0 && isEmpty(x)) x--;
    return bitmap.width - 1 - x;
  }, image);
  expect(emptyColumnsAtTheEnd).toBeLessThanOrEqual(3);
});
