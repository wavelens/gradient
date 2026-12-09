/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { expect, test } from '@playwright/test';
import { createProjectThroughDialogAndReturnSlug } from './test-accounts-storage-state-and-entity-names';

const repository = 'https://git.example.com/acme/pasted-app.git';

test('a repository URL pasted into a project without tasks opens the new task', async ({ page }) => {
  const project = await createProjectThroughDialogAndReturnSlug(page);
  const url = page.getByRole('main').getByRole('textbox', { name: 'Repository URL' });

  await expect(url).toBeFocused();
  await url.fill(repository);
  await url.press('Enter');

  await expect(page).toHaveURL(`/project/${project}/task/pasted-app`);
  await expect(page.getByRole('link', { name: repository })).toBeVisible();
});

test('a repository URL pasted on the create project page creates a project and opens its task of the same name', async ({ page }) => {
  await page.goto('/projects/new');
  const url = page.getByRole('main').getByRole('textbox', { name: 'Repository URL' });

  await url.fill(repository);
  await url.press('Enter');

  await expect(page).toHaveURL(/\/project\/([^/]+)\/task\/\1$/);
  await expect(page.getByRole('link', { name: repository })).toBeVisible();
});
