/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { BuildGraph, BuildStatus, DependencyGraphNode } from '@core/models';
import { buildPhase } from '@shared/evaluation';

export interface FetchedDependencyGraph {
  root: string;
  nodes: ReadonlyMap<string, DependencyGraphNode>;
  directDependencyIdsByDerivation: ReadonlyMap<string, readonly string[]>;
  completeDependencyListIds: ReadonlySet<string>;
}

const STATUS_ORDER: readonly (string | null)[] = [
  'FailedPermanent', 'FailedTimeout', 'DependencyFailed', 'Aborted', 'Building',
  'FailedTransient', 'Queued', 'Created', 'Skipped', 'Completed', 'Substituted', null,
];

const statusRank = (node: DependencyGraphNode) => STATUS_ORDER.indexOf(node.status ?? null);

export const compareRowsFailedFirst = (a: DependencyGraphNode, b: DependencyGraphNode) =>
  statusRank(a) - statusRank(b) || a.name.localeCompare(b.name);

export function isBuilt(node: DependencyGraphNode): boolean {
  return node.status == null || buildPhase(node.status as BuildStatus) === 'success';
}

export interface DirectDependents {
  nodes: DependencyGraphNode[];
  complete: boolean;
}

export function directDependents(graph: BuildGraph): DirectDependents {
  const byId = new Map(graph.nodes.map((node) => [node.id, node]));
  const ids = graph.edges.filter((edge) => edge.source === graph.root).map((edge) => edge.target);
  return {
    nodes: [...new Set(ids)].flatMap((id) => byId.get(id) ?? []).sort(compareRowsFailedFirst),
    complete: !graph.truncated_node_ids.includes(graph.root),
  };
}

function buildDerivationDependencyMap(graph: BuildGraph): Map<string, string[]> {
  const ids = new Map<string, string[]>();
  for (const { source, target } of graph.edges) {
    const list = ids.get(target) ?? [];
    if (!list.includes(source)) list.push(source);
    ids.set(target, list);
  }
  return ids;
}

export function addBuildGraph(fetched: FetchedDependencyGraph | null, graph: BuildGraph): FetchedDependencyGraph {
  const nodes = new Map(fetched?.nodes);
  for (const node of graph.nodes) nodes.set(node.id, node);
  const merged = new Map(fetched?.directDependencyIdsByDerivation);
  for (const [id, list] of buildDerivationDependencyMap(graph)) merged.set(id, [...new Set([...(merged.get(id) ?? []), ...list])]);
  const truncated = new Set(graph.truncated_node_ids);
  return {
    root: fetched?.root ?? graph.root,
    nodes,
    directDependencyIdsByDerivation: merged,
    completeDependencyListIds: new Set([
      ...(fetched?.completeDependencyListIds ?? []),
      ...graph.nodes.map((node) => node.id).filter((id) => !truncated.has(id)),
    ]),
  };
}

export function getDirectDependencies(fetched: FetchedDependencyGraph, id: string): DependencyGraphNode[] {
  return (fetched.directDependencyIdsByDerivation.get(id) ?? [])
    .flatMap((dependency) => fetched.nodes.get(dependency) ?? [])
    .sort(compareRowsFailedFirst);
}

export function findShortestDerivationPath(fetched: FetchedDependencyGraph, target: string): string[] | null {
  const previous = new Map<string, string | null>([[fetched.root, null]]);
  const queue = [fetched.root];
  for (const id of queue) {
    if (id === target) {
      const path = [];
      for (let step: string | null = id; step != null; step = previous.get(step)!) path.unshift(step);
      return path;
    }
    for (const dependency of fetched.directDependencyIdsByDerivation.get(id) ?? []) {
      if (previous.has(dependency)) continue;
      previous.set(dependency, id);
      queue.push(dependency);
    }
  }
  return null;
}
