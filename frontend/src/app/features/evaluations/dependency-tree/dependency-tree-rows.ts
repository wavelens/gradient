/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { BuildGraph, BuildStatus, DependencyGraphNode } from '@core/models';
import { buildPhase, type StatusPhase } from '@shared/evaluation';

export type DependencySide = 'dependencies' | 'dependents';

export type BuildColumnRow =
  | { kind: 'build'; node: DependencyGraphNode }
  | { kind: 'group'; label: string; nodes: DependencyGraphNode[] };

const STATUS_ORDER: readonly (string | null)[] = [
  'FailedPermanent', 'FailedTimeout', 'DependencyFailed', 'Aborted', 'Building',
  'FailedTransient', 'Queued', 'Created', 'Skipped', 'Completed', 'Substituted', null,
];

const GROUPS: readonly { label: string; holds: (status: string | null) => boolean }[] = [
  { label: 'From cache', holds: (status) => status === 'Substituted' },
  { label: 'No build', holds: (status) => status == null },
];

const statusRank = (node: DependencyGraphNode) => STATUS_ORDER.indexOf(node.status ?? null);

export function isBuilt(node: DependencyGraphNode): boolean {
  return node.status == null || buildPhase(node.status as BuildStatus) === 'success';
}

export function directNeighbours(graph: BuildGraph, side: DependencySide): DependencyGraphNode[] {
  const byId = new Map(graph.nodes.map((node) => [node.id, node]));
  const ids = side === 'dependencies'
    ? graph.edges.filter((edge) => edge.target === graph.root).map((edge) => edge.source)
    : graph.edges.filter((edge) => edge.source === graph.root).map((edge) => edge.target);
  return [...new Set(ids)].flatMap((id) => byId.get(id) ?? []);
}

export function buildSideColumnRows(graph: BuildGraph | null, side: DependencySide, search: string, unfinishedOnly: boolean): BuildColumnRow[] {
  if (!graph) return [];
  const query = search.trim().toLowerCase();
  const candidates = query
    ? graph.nodes.filter((node) => node.id !== graph.root && node.name.toLowerCase().includes(query))
    : directNeighbours(graph, side);
  const shown = candidates
    .filter((node) => !unfinishedOnly || !isBuilt(node))
    .sort((a, b) => statusRank(a) - statusRank(b) || a.name.localeCompare(b.name));

  const rows: BuildColumnRow[] = [];
  for (const group of GROUPS) {
    const members = shown.filter((node) => group.holds(node.status ?? null));
    if (members.length > 1) rows.push({ kind: 'group', label: group.label, nodes: members });
  }
  const grouped = new Set(rows.flatMap((row) => (row.kind === 'group' ? row.nodes : [])));
  return [...shown.filter((node) => !grouped.has(node)).map((node) => ({ kind: 'build' as const, node })), ...rows];
}

export function countBuildsByPhaseExcludingFocused(graph: BuildGraph | null): { phase: StatusPhase; count: number }[] {
  if (!graph) return [];
  const counts = new Map<StatusPhase, number>();
  for (const node of graph.nodes) {
    if (node.id === graph.root || node.status == null) continue;
    const phase = buildPhase(node.status as BuildStatus);
    counts.set(phase, (counts.get(phase) ?? 0) + 1);
  }
  const order: StatusPhase[] = ['failure', 'aborted', 'running', 'waiting', 'queued', 'success'];
  return order.filter((phase) => counts.has(phase)).map((phase) => ({ phase, count: counts.get(phase)! }));
}
