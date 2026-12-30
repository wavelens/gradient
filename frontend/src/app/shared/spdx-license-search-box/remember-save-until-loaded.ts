/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injector, type Signal, afterNextRender, computed, effect, inject, linkedSignal } from '@angular/core';
import { ConfirmService } from '@shared/confirm';
import { LicenseListsLoader } from './license-lists-loader';

interface LicenseForm {
  licenses: () => readonly (string | null | undefined)[];
  input: () => unknown;
  save: () => void;
  isLeavingForm?: () => boolean;
}

export function rememberSaveUntilLoaded({ licenses, input, save, isLeavingForm = () => false }: LicenseForm): { saveWaitingForLicenseLists: Signal<boolean>; saveWaitsForLicenseLists: () => boolean } {
  const loader = inject(LicenseListsLoader);
  const injector = inject(Injector);
  const confirm = inject(ConfirmService);
  const typedInput = computed(() => JSON.stringify(input(), (key, value: unknown) => (key === 'license' ? undefined : value)));
  const isLeaving = computed(() => !!confirm.pending() || isLeavingForm());
  const waiting = linkedSignal({ source: () => [typedInput(), isLeaving()], computation: () => false });

  effect(() => {
    if (!waiting() || loader.loading()) return;
    // The search box can replace the typed text with the checked license during this render.
    afterNextRender(() => {
      if (!waiting()) return;
      waiting.set(false);
      if (!loader.failed()) save();
    }, { injector });
  });

  return {
    saveWaitingForLicenseLists: waiting.asReadonly(),
    saveWaitsForLicenseLists: () => {
      waiting.set(loader.loading() && licenses().some(Boolean));
      return waiting();
    },
  };
}
