/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture } from '@angular/core/testing';
import { GitHostConnectionSummary, ProjectTaskRepositorySummary } from '@core/models';

export const web: ProjectTaskRepositorySummary = {
  id: 'r1',
  repository: 'https://github.com/acme/web',
  git_host_connection: 'c1',
  git_host_connection_display_name: 'Acme GitHub',
  sync_on_push: true,
  managed: false,
  created_by: 'alice',
  created_at: '2026-10-01T00:00:00',
  last_applied_commit_hash: '0123456789abcdef0123456789abcdef01234567',
  gradient_sync_finished_at: '2026-10-02T00:00:00',
  last_sync_failed: false,
  last_sync_error: null,
  last_failed_commit_hash: null,
  tasks: [
    { name: 'web-main', display_name: 'Main', active: true },
    { name: 'web-old', display_name: 'Old', active: false },
  ],
};

export function connection(id: string, display_name: string): GitHostConnectionSummary {
  return { id, name: id, display_name, owner: { type: 'project', name: 'acme' }, git_host_type: 'github' } as GitHostConnectionSummary;
}

export async function settled(fixture: ComponentFixture<unknown>): Promise<void> {
  fixture.detectChanges();
  await fixture.whenStable();
  fixture.detectChanges();
}

export function buttonIn(root: ParentNode, text: string): HTMLButtonElement | null {
  const wanted = text.toLowerCase();
  return Array.from(root.querySelectorAll('button')).find((button) => button.textContent?.trim().toLowerCase().includes(wanted)) ?? null;
}

export async function chooseOption(fixture: ComponentFixture<unknown>, selectId: string, label: string): Promise<void> {
  document.getElementById(selectId)!.click();
  await settled(fixture);
  const option = Array.from(document.querySelectorAll<HTMLElement>('[role="option"]')).find((entry) => entry.textContent?.includes(label));
  option!.click();
  await settled(fixture);
}
