/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

const LABEL_OVERRIDES: Record<string, string> = {
  readStore: 'read cache',
  writeStore: 'write cache',
  manageWebhooks: 'manage event notifications',
  manageCacheWebhooks: 'manage event notifications',
  manageCacheNotices: 'manage notices',
  manageIntegrations: 'manage git host connections',
};

const ACRONYMS: ReadonlySet<string> = new Set(['ssh', 'api']);

export function permissionLabel(id: string): string {
  return (
    LABEL_OVERRIDES[id] ??
    id
      .replace(/([a-z0-9])([A-Z])/g, '$1 $2')
      .replace(/([A-Z]+)([A-Z][a-z])/g, '$1 $2')
      .replace(/[_-]+/g, ' ')
      .toLowerCase()
      .split(' ')
      .map((word) => (ACRONYMS.has(word) ? word.toUpperCase() : word))
      .join(' ')
  );
}

function joinWithAmpersand(words: readonly string[]): string {
  return words.length <= 1 ? words.join('') : `${words.slice(0, -1).join(', ')} & ${words.at(-1)}`;
}

/// Groups the verbs of each resource, so `viewCache, readStore, writeStore` reads `view, read & write cache`.
export function summarizePermissions(ids: readonly string[], maxResources = Infinity): string {
  const verbsByResource = new Map<string, Set<string>>();
  for (const id of ids) {
    const [verb, ...resource] = permissionLabel(id).split(' ');
    const key = resource.join(' ');
    verbsByResource.set(key, (verbsByResource.get(key) ?? new Set()).add(verb));
  }
  if (verbsByResource.size === 0) return 'No permissions';
  const groups = [...verbsByResource].map(([resource, verbs]) => [joinWithAmpersand([...verbs]), resource].filter(Boolean).join(' '));
  const shown = groups.slice(0, maxResources);
  const hidden = groups.length - shown.length;
  return [...shown, ...(hidden > 0 ? [`+${hidden} more`] : [])].join(' · ');
}

export function permissionLabelWithCapitalizedFirstLetter(id: string): string {
  const label = permissionLabel(id);
  return label.charAt(0).toUpperCase() + label.slice(1);
}
