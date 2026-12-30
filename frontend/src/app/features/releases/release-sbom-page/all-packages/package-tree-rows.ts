/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { PackageRow } from '@core/models';

export interface PackageTreeRow {
  key: string;
  depth: number;
  heading: string;
  package: PackageRow | null;
  childCount: number;
  isOpen: boolean;
  position: number;
  siblingCount: number;
}

export interface PackageTreeInput {
  sortedPackages: readonly PackageRow[];
  roots: readonly string[];
  parents: ReadonlyMap<string, string | null>;
  openKeys: ReadonlySet<string>;
}

export const configurationGroup = 'Built from your configuration';
export const notDeliveredGroup = 'Needed, but not delivered';
const isInTree = ({ delivered, from_product_settings }: PackageRow) => delivered && !from_product_settings;

export function buildVisibleTreeRows({ sortedPackages, roots, parents, openKeys }: PackageTreeInput): PackageTreeRow[] {
  const places = new Map(sortedPackages.map(({ id }, index) => [id, index]));
  const rows: PackageTreeRow[] = [];
  const listChildren = (ids: readonly string[], ancestors: readonly string[]) =>
    ids
      .filter((id) => !ancestors.includes(id))
      .flatMap((id) => places.get(id) ?? [])
      .sort((a, b) => a - b)
      .map((index) => sortedPackages[index])
      .filter(isInTree);
  const addPackages = (siblings: readonly PackageRow[], parentKey: string, ancestors: readonly string[]) =>
    siblings.forEach((entry, index) => {
      const key = `${parentKey}/${entry.id}`;
      const path = [...ancestors, entry.id];
      const children = listChildren(entry.depends_on, path);
      const isOpen = children.length > 0 && openKeys.has(key);
      rows.push({ key, depth: path.length - 1, heading: entry.name, package: entry, childCount: children.length, isOpen, position: index + 1, siblingCount: siblings.length });
      if (isOpen) addPackages(children, key, path);
    });
  const addGroup = (heading: string, members: readonly PackageRow[]) => {
    if (!members.length) return;
    const isOpen = openKeys.has(heading);
    rows.push({ key: heading, depth: 0, heading, package: null, childCount: members.length, isOpen, position: 1, siblingCount: 1 });
    if (isOpen) addPackages(members, heading, [heading]);
  };
  const isTop = (entry: PackageRow) => roots.includes(entry.id) || (!parents.has(entry.id) && isInTree(entry));
  addPackages(sortedPackages.filter(isTop), '', []);
  addGroup(configurationGroup, sortedPackages.filter((entry) => entry.from_product_settings && !roots.includes(entry.id)));
  addGroup(notDeliveredGroup, sortedPackages.filter(({ delivered }) => !delivered));
  return rows;
}

export function searchPackages(sortedPackages: readonly PackageRow[], text: string): PackageRow[] {
  const words = text.toLowerCase().split(/\s+/).filter(Boolean);
  return sortedPackages.filter(({ name, version, license, creator }) => {
    const searched = [name, version, license, creator].join(' ').toLowerCase();
    return words.every((word) => searched.includes(word));
  });
}

export function shortenPath(names: readonly string[]): string {
  const shown = names.length > 3 ? [names[0], `… ${names.length - 2} more …`, names[names.length - 1]] : names;
  return shown.join(' › ');
}
