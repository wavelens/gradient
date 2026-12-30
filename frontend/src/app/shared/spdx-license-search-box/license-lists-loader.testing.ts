/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { LicenseListsLoader } from './license-lists-loader';

export async function preloadLicenseLists(): Promise<void> {
  await Promise.all([import('./spdx-licenses.json'), import('./scancode-licenses.json')]);
}

export function provideDelayedLicenseLists() {
  const lists = signal<ReturnType<LicenseListsLoader['lists']>>(null);
  const loading = signal(true);
  const failed = signal(false);
  TestBed.configureTestingModule({ providers: [{ provide: LicenseListsLoader, useValue: { lists, loading, failed, load: () => undefined } }] });
  return {
    arrive: () => {
      lists.set({ licenses: { ISC: 'ISC License', MIT: 'MIT License' }, exceptions: {}, scancode: {} });
      loading.set(false);
    },
    fail: () => {
      failed.set(true);
      loading.set(false);
    },
  };
}
