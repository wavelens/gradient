/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import type { ComponentFixture } from '@angular/core/testing';
import { defer, of, tap } from 'rxjs';
import { vi } from 'vitest';
import type { SbomApiService } from '@core/services/sbom-api.service';
import type { UnsavedValueDraft } from './package-values/value-change-question';
import type { ReleaseAnswerContext } from './release-answer-context';
import { SbomChangeSender } from './sbom-change-sender';
import { buildSbomPage } from './sbom-page.testing';

export function buildChangeSender(api: object): SbomChangeSender {
  const changeSender = new SbomChangeSender(api as SbomApiService, 'r1');
  changeSender.storeLoadedPage(buildSbomPage({ evaluation: 'e1', change_key: 'k1' }), { productName: 'gateway', releaseVersion: '2.4.0', publishedVersion: null, manufacturer: { name: 'Acme GmbH', contact: 'https://acme.example', managed: false } });
  return changeSender;
}

export function buildAnswerContext(fields: Partial<ReleaseAnswerContext> = {}, api: object = {}): ReleaseAnswerContext {
  const saving = signal(false);
  return {
    project: 'acme',
    task: 'gateway',
    release: 'r1',
    evaluation: 'e1',
    changeSender: buildChangeSender(api),
    nameOf: (id) => (id === 'product' ? 'gateway' : id.replace(/(.)@[^@]*$/, '$1')),
    canEdit: true,
    manufacturer: { name: 'Acme GmbH', contact: 'https://acme.example', managed: false },
    customLicenses: [],
    readers: [],
    otherReleases: [],
    releasesByVersion: [{ id: 'r1', version: '2.4.0' }],
    releaseScope: { type: 'this_release_and_later', below_version: null },
    saving,
    unsavedValueDrafts: signal<ReadonlyMap<string, UnsavedValueDraft>>(new Map()),
    runWhileSaving: (request) => defer(() => {
      saving.set(true);
      return request.pipe(tap({ next: () => saving.set(false), error: () => saving.set(false) }));
    }),
    showAnswerSaved: vi.fn(),
    undoSavedAnswersAfterSave: vi.fn(() => of(null)),
    onLicenseCreated: vi.fn(),
    onManufacturerSaved: vi.fn(),
    reloadAndShow: vi.fn(() => of(null)),
    reloadOnReleaseChange: vi.fn(),
    ...fields,
  };
}

export const releaseSbomPageTestActions = {
  async settle(fixture: ComponentFixture<unknown>): Promise<void> {
    for (let round = 0; round < 3; round++) {
      fixture.detectChanges();
      await new Promise((resolve) => setTimeout(resolve));
    }
    fixture.detectChanges();
  },
  clean(element: Element | null | undefined): string {
    if (!element) return '';
    const texts = document.createTreeWalker(element, NodeFilter.SHOW_TEXT, (node) => (node.parentElement?.closest('.material-symbols-outlined, [hidden]') ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT));
    const parts: string[] = [];
    while (texts.nextNode()) parts.push(texts.currentNode.textContent ?? '');
    return parts.join(' ').replace(/\s+/g, ' ').trim();
  },
  dialog: (): HTMLElement | null => document.querySelector<HTMLElement>('.gr-dialog'),
  find(root: ParentNode, label: string): HTMLButtonElement | undefined {
    const { clean } = releaseSbomPageTestActions;
    return [...root.querySelectorAll<HTMLButtonElement>('button, a, [role=menuitem]')].find((element) => clean(element) === label || element.getAttribute('aria-label') === label);
  },
  async press(fixture: ComponentFixture<unknown>, root: ParentNode, label: string): Promise<void> {
    const button = releaseSbomPageTestActions.find(root, label);
    if (!button) throw new Error(`No button "${label}" in: ${releaseSbomPageTestActions.clean(root as Element)}`);
    button.click();
    await releaseSbomPageTestActions.settle(fixture);
  },
  async type(fixture: ComponentFixture<unknown>, field: Element | null | undefined, text: string): Promise<void> {
    if (!field) throw new Error('No such field');
    (field as HTMLInputElement).value = text;
    field.dispatchEvent(new Event('input', { bubbles: true }));
    await releaseSbomPageTestActions.settle(fixture);
  },
  async typeLicense(fixture: ComponentFixture<unknown>, license: string): Promise<void> {
    await releaseSbomPageTestActions.type(fixture, document.querySelector('app-spdx-license-search-box input'), license);
    await vi.waitFor(() => {
      fixture.detectChanges();
      if (!document.querySelector('.cdk-overlay-container [role=option]')) throw new Error('The licenses are loading');
    }, 5000);
    await releaseSbomPageTestActions.settle(fixture);
  },
  fieldOf(root: ParentNode, label: string): HTMLInputElement | null {
    const { clean } = releaseSbomPageTestActions;
    const field = [...root.querySelectorAll('gr-form-field')].find((element) => clean(element.querySelector('label')).replace(/ ?\*$/, '') === label);
    return field?.querySelector<HTMLInputElement>('input, textarea') ?? null;
  },
  removeDialogs(): void {
    document.querySelectorAll('.cdk-overlay-container').forEach((element) => (element.innerHTML = ''));
  },
};
