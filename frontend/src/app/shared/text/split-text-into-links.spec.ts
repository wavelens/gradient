/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { splitTextIntoLinks } from './split-text-into-links';

describe('splitTextIntoLinks', () => {
  it('keeps text without web addresses as one part', () => {
    expect(splitTextIntoLinks('Maintenance on Saturday')).toEqual([{ text: 'Maintenance on Saturday' }]);
    expect(splitTextIntoLinks('')).toEqual([]);
  });

  it('splits web addresses out of the surrounding text', () => {
    expect(splitTextIntoLinks('See https://status.gradient.ci/incidents?id=4 for details')).toEqual([
      { text: 'See ' },
      { text: 'https://status.gradient.ci/incidents?id=4', href: 'https://status.gradient.ci/incidents?id=4' },
      { text: ' for details' },
    ]);
  });

  it('leaves sentence punctuation and closing brackets outside the link', () => {
    expect(splitTextIntoLinks('Read http://a.example/x. Or (https://b.example/y), please')).toEqual([
      { text: 'Read ' },
      { text: 'http://a.example/x', href: 'http://a.example/x' },
      { text: '. Or (' },
      { text: 'https://b.example/y', href: 'https://b.example/y' },
      { text: '), please' },
    ]);
  });

  it('keeps balanced brackets inside the link', () => {
    expect(splitTextIntoLinks('https://en.wikipedia.org/wiki/Nix_(package_manager)')).toEqual([
      { text: 'https://en.wikipedia.org/wiki/Nix_(package_manager)', href: 'https://en.wikipedia.org/wiki/Nix_(package_manager)' },
    ]);
  });

  it('ignores other schemes', () => {
    expect(splitTextIntoLinks('javascript:alert(1) ftp://host')).toEqual([{ text: 'javascript:alert(1) ftp://host' }]);
  });
});
