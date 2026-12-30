/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { splitMessageIntoMonoParts } from './release-status-description.component';

const mono = (message: string, values: string[]) => splitMessageIntoMonoParts(message, values).filter((part) => part.mono).map(({ text }) => text);

describe('splitMessageIntoMonoParts', () => {
  it('keeps the whole message', () => {
    const message = 'packages.x86_64-linux.gateway was not built in 3f9c1aa';
    const parts = splitMessageIntoMonoParts(message, ['packages.x86_64-linux.gateway', '3f9c1aa']);
    expect(parts.map(({ text }) => text).join('')).toBe(message);
    expect(parts.filter((part) => part.mono).map(({ text }) => text)).toEqual(['packages.x86_64-linux.gateway', '3f9c1aa']);
  });

  it('marks only whole names', () => {
    expect(mono('gateway-cli and gateway.', ['gateway'])).toEqual(['gateway']);
    expect(mono('packages-x86', ['packages.x86'])).toEqual([]);
  });

  it('marks nothing without a name', () => {
    expect(splitMessageIntoMonoParts('Waiting for a worker', [])).toEqual([{ text: 'Waiting for a worker', mono: false }]);
  });
});
