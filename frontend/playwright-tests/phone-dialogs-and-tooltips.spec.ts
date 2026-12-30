/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { expect, test, type Locator } from '@playwright/test';
import { createProjectThroughDialogAndReturnSlug, createUniqueTestEntityName } from './test-accounts-storage-state-and-entity-names';

const phoneViewportSize = { width: 375, height: 812 };

async function requireBoundingBox(locator: Locator): Promise<{ x: number; y: number; width: number; height: number }> {
  await expect(locator).toBeVisible();
  const box = await locator.boundingBox();
  if (!box) throw new Error(`${locator} has no size`);
  return box;
}

test('a long form scrolls inside a phone window', async ({ page }) => {
  const viewport = { width: 375, height: 480 };
  await page.setViewportSize(viewport);
  await page.goto('/projects/new');
  await page.getByRole('button', { name: 'Create empty project' }).click();
  const dialog = page.getByRole('dialog', { name: 'Create Project' });
  await expect(async () => {
    const box = await requireBoundingBox(dialog);
    expect(box.x).toBeGreaterThan(0);
    expect(box.y).toBeGreaterThan(0);
    expect(box.x + box.width).toBeLessThan(viewport.width);
    expect(box.y + box.height).toBeLessThan(viewport.height);
  }).toPass();
  expect(await dialog.locator('.gr-dialog__content').evaluate((content) => content.scrollHeight > content.clientHeight)).toBe(true);
  await expect(dialog.getByRole('button', { name: 'Create' })).toBeInViewport();
});

test('a short form stays a small dialog on phones and the reason of a disabled menu item covers no item', async ({ page }) => {
  const project = await createProjectThroughDialogAndReturnSlug(page);
  const worker = createUniqueTestEntityName('pw-worker');
  await page.setViewportSize(phoneViewportSize);
  await page.goto(`/project/${project}/workers`);
  await page.getByRole('button', { name: 'Register Worker' }).click();

  const dialog = page.getByRole('dialog', { name: 'Register Worker' });
  await expect(async () => {
    const box = await requireBoundingBox(dialog);
    expect(box.x).toBeGreaterThan(0);
    expect(box.y).toBeGreaterThan(0);
    expect(box.x + box.width).toBeLessThan(phoneViewportSize.width);
    expect(box.y + box.height).toBeLessThan(phoneViewportSize.height);
  }).toPass();
  await dialog.getByRole('textbox', { name: 'Display Name' }).fill(worker);
  await dialog.getByRole('button', { name: 'Register' }).click();
  await page.getByRole('button', { name: "I've saved the token" }).click();
  await expect(page.getByText(worker)).toBeVisible();

  for (const viewport of [{ width: 280, height: 653 }, phoneViewportSize, { width: 1280, height: 720 }]) {
    await page.setViewportSize(viewport);
    await page.getByRole('button', { name: 'Worker actions' }).click();
    const disabledItem = page.getByRole('menuitem', { name: 'Test worker' });
    await expect(disabledItem).toBeVisible();
    await disabledItem.hover();
    const tooltip = page.locator('.gr-tooltip', { hasText: 'Worker is offline' });
    await expect(async () => {
      const covering = await requireBoundingBox(tooltip);
      for (const item of await page.getByRole('menuitem').all()) {
        const covered = await requireBoundingBox(item);
        const apart =
          covering.x >= covered.x + covered.width ||
          covering.x + covering.width <= covered.x ||
          covering.y >= covered.y + covered.height ||
          covering.y + covering.height <= covered.y;
        expect(apart).toBe(true);
      }
      if (viewport.width === 1280) {
        const item = await requireBoundingBox(disabledItem);
        expect(Math.abs(item.x - 6 - covering.x - covering.width)).toBeLessThanOrEqual(1);
      }
    }).toPass({ timeout: 10_000 });
    await page.keyboard.press('Escape');
    await expect(page.getByRole('menu')).toHaveCount(0);
  }
});
