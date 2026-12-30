/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { BuildGraph, BuildStatus, DependencyGraphNode, DependencyUse } from '@core/models';
import { buildPhase } from '@shared/evaluation';

export interface FetchedDependencyGraph {
  root: string;
  nodes: ReadonlyMap<string, DependencyGraphNode>;
  directDependencyUsesByDerivation: ReadonlyMap<string, ReadonlyMap<string, DependencyUse>>;
  completeDependencyListIds: ReadonlySet<string>;
}

const STATUS_ORDER: readonly (string | null)[] = [
  'FailedPermanent', 'FailedTimeout', 'DependencyFailed', 'Aborted', 'Building',
  'FailedTransient', 'Queued', 'Created', 'Skipped', 'Completed', 'Substituted', null,
];

const statusRank = (node: DependencyGraphNode) => STATUS_ORDER.indexOf(node.status ?? null);

export const compareRowsFailedFirst = (a: DependencyGraphNode, b: DependencyGraphNode) =>
  statusRank(a) - statusRank(b) || a.name.localeCompare(b.name);

const dependencyKindOrder: readonly DependencyUse[] = ['runtime', 'build_time', 'source'];

export const dependencyUseHeadings: Record<DependencyUse, string> = {
  runtime: 'Runtime',
  build_time: 'Build time',
  source: 'Sources',
};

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

function buildDerivationDependencyMap(graph: BuildGraph): Map<string, Map<string, DependencyUse>> {
  const uses = new Map<string, Map<string, DependencyUse>>();
  for (const { source, target, kind } of graph.edges) {
    const dependencies = uses.get(target) ?? new Map<string, DependencyUse>();
    if (!dependencies.has(source)) dependencies.set(source, kind ?? 'build_time');
    uses.set(target, dependencies);
  }
  return uses;
}

export function addBuildGraph(fetched: FetchedDependencyGraph | null, graph: BuildGraph): FetchedDependencyGraph {
  const nodes = new Map(fetched?.nodes);
  for (const node of graph.nodes) nodes.set(node.id, node);
  const merged = new Map(fetched?.directDependencyUsesByDerivation);
  for (const [id, uses] of buildDerivationDependencyMap(graph)) merged.set(id, new Map([...uses, ...(merged.get(id) ?? [])]));
  const truncated = new Set(graph.truncated_node_ids);
  return {
    root: fetched?.root ?? graph.root,
    nodes,
    directDependencyUsesByDerivation: merged,
    completeDependencyListIds: new Set([
      ...(fetched?.completeDependencyListIds ?? []),
      ...graph.nodes.map((node) => node.id).filter((id) => !truncated.has(id)),
    ]),
  };
}

export function getDirectDependencyUse(fetched: FetchedDependencyGraph, parent: string, dependency: string): DependencyUse {
  return fetched.directDependencyUsesByDerivation.get(parent)?.get(dependency) ?? 'build_time';
}

export function getDirectDependencies(fetched: FetchedDependencyGraph, id: string): DependencyGraphNode[] {
  const kindRank = (node: DependencyGraphNode) => dependencyKindOrder.indexOf(getDirectDependencyUse(fetched, id, node.id));
  return [...(fetched.directDependencyUsesByDerivation.get(id)?.keys() ?? [])]
    .flatMap((dependency) => fetched.nodes.get(dependency) ?? [])
    .sort((a, b) => kindRank(a) - kindRank(b) || compareRowsFailedFirst(a, b));
}

export function findPackageParents(roots: readonly string[], getDependencies: (id: string) => Iterable<string>): Map<string, string | null> {
  const parents = new Map<string, string | null>(roots.map((root) => [root, null]));
  for (const id of parents.keys()) {
    for (const dependency of getDependencies(id)) {
      if (!parents.has(dependency)) parents.set(dependency, id);
    }
  }
  return parents;
}

export function readPathFromRoot(parents: ReadonlyMap<string, string | null>, target: string): string[] | null {
  if (!parents.has(target)) return null;
  const path: string[] = [];
  for (let id: string | null = target; id !== null; id = parents.get(id) ?? null) path.unshift(id);
  return path;
}

export function findShortestDerivationPath(fetched: FetchedDependencyGraph, target: string): string[] | null {
  return readPathFromRoot(findPackageParents([fetched.root], (id) => fetched.directDependencyUsesByDerivation.get(id)?.keys() ?? []), target);
}
