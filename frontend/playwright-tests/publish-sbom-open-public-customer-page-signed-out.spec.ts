/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { expect, test } from '@playwright/test';

test('customers can download the published SBOM of a release without signing in', async ({ page, browser }) => {
  await page.goto('/project/stateproject/sbom');
  await page.getByRole('textbox', { name: 'Company' }).fill('Acme GmbH');
  await page.getByRole('textbox', { name: 'Email or website' }).fill('info@acme.example');
  await page.getByRole('textbox', { name: 'Security contact' }).fill('security@acme.example');
  await page.getByRole('button', { name: 'Save Changes' }).click();
  await expect(page.getByRole('status').filter({ hasText: 'saved' })).toBeVisible();

  await page.goto('/project/stateproject/task/statetask/releases');
  await page.getByRole('button', { name: 'New release' }).click();
  const newRelease = page.getByRole('dialog', { name: 'New release' });
  await newRelease.getByRole('textbox', { name: 'Product' }).fill('Gateway');
  await newRelease.getByRole('textbox', { name: 'Version' }).fill('1.0.0');
  await newRelease.getByRole('button', { name: 'Create release' }).click();

  await expect(page.getByRole('heading', { level: 1, name: 'SBOM of Gateway 1.0.0' })).toBeVisible();
  await expect(page.getByText('3 to fix')).toBeVisible();
  await page.getByRole('button', { name: 'gateway 1.0.0', exact: true }).click();
  await page.getByRole('radio', { name: 'A known license' }).check();
  await page.getByRole('combobox', { name: 'License' }).fill('MIT');
  await page.getByRole('button', { name: 'Save and next' }).click();
  await expect(page.getByText('2 to fix')).toBeVisible();

  const missingInformation = 'The license of the product follows.';
  const releaseId = new URL(page.url()).pathname.split('/').at(-1);
  const publishing = await page.request.post(`/api/v1/releases/${releaseId}/published`, { data: { reason: missingInformation } });
  expect(publishing.ok(), await publishing.text()).toBe(true);

  await page.getByRole('button', { name: 'Actions for Gateway 1.0.0' }).click();
  await page.getByRole('menuitem', { name: 'Product settings' }).click();
  await page.getByRole('checkbox', { name: 'Public customer page' }).check();
  await page.getByRole('button', { name: 'Save Changes' }).click();
  const customerPath = new URL(await page.getByRole('textbox', { name: 'Customer link' }).inputValue()).pathname;

  const signedOut = await browser.newContext({ storageState: { cookies: [], origins: [] } });
  const customerPage = await signedOut.newPage();
  await customerPage.goto(customerPath);
  await expect(customerPage.getByRole('heading', { level: 1, name: 'Gateway' })).toBeVisible();
  await expect(customerPage.getByText('Acme GmbH')).toBeVisible();
  await expect(customerPage.getByRole('heading', { level: 2, name: '1.0.0' })).toBeVisible();
  await expect(customerPage.getByText(missingInformation)).toBeVisible();
  await expect(customerPage.getByRole('link', { name: 'security@acme.example' })).toBeVisible();
  await expect(customerPage.getByRole('navigation')).toHaveCount(0);

  for (const format of ['CycloneDX', 'SPDX']) {
    const downloading = customerPage.waitForEvent('download');
    await customerPage.getByRole('link', { name: `Download ${format} for 1.0.0`, exact: true }).click();
    expect((await downloading).suggestedFilename()).toContain('1.0.0');
  }
  await signedOut.close();
});
