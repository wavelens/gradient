/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { getEntryPointParentPath, getEntryPointShortName, groupEntryPoints } from './entry-point-groups';
import { EntryPointSummary, FailedAttributeSummary } from '@core/models';

const ep = (attr: string, architecture = 'x86_64-linux') =>
  ({ id: attr, eval: attr, architecture }) as EntryPointSummary;

const shape = (eps: EntryPointSummary[], failed: FailedAttributeSummary[] = []) =>
  groupEntryPoints(eps, failed).map((g) => [g.title, g.rows.map((r) => r.label)]);

describe('groupEntryPoints', () => {
  it('heads the rows with their attribute set and drops it and the architecture from the labels', () => {
    expect(shape([ep('packages.x86_64-linux.hello'), ep('packages."x86_64-linux"."foo.bar"')]))
      .toEqual([['Packages', ['hello', 'foo.bar']]]);
  });

  it('keeps a second segment that is not the entry point architecture', () => {
    expect(shape([ep('legacyPackages.x86_64-linux.python3Packages.requests'), ep('lib.aarch64-linux.hello')]))
      .toEqual([
        ['Legacy Packages', ['python3Packages.requests']],
        ['Lib', ['aarch64-linux.hello']],
      ]);
  });

  it('gives every attribute set its own heading in the order the rows arrive', () => {
    expect(shape([ep('checks.x86_64-linux.fmt'), ep('packages.x86_64-linux.hello'), ep('checks.x86_64-linux.lint')]))
      .toEqual([
        ['Checks', ['fmt', 'lint']],
        ['Packages', ['hello']],
      ]);
  });

  it('puts the other set last after the sets it sorts among', () => {
    expect(shape([ep('checks.x86_64-linux.fmt'), ep('other.x86_64-linux.tool'), ep('others.x86_64-linux.misc'), ep('packages.x86_64-linux.hello')])
      .map(([title]) => title))
      .toEqual(['Checks', 'Packages', 'Other', 'Others']);
  });

  /// A NixOS flake's entry points all end `.config.system.build.toplevel`, so the
  /// last segment labelled every row of a 74-host list `toplevel`.
  it('drops the trailing segments every row of a set shares', () => {
    const host = (n: string) => ep(`nixosConfigurations.${n}.config.system.build.toplevel`);
    expect(shape([host('broker'), host('caveman')])).toEqual([['Nixos Configurations', ['broker', 'caveman']]]);
  });

  it('never strips a label down to nothing', () => {
    expect(shape([ep('hello'), ep('packages.x86_64-linux.default')]))
      .toEqual([
        ['Hello', ['hello']],
        ['Packages', ['default']],
      ]);
  });

  it('Attributes that failed evaluation come before their built siblings', () => {
    const host = (n: string) => `nixosConfigurations.${n}.config.system.build.toplevel`;
    const groups = groupEntryPoints([ep(host('a')), ep(host('c'))], [{ eval: host('b'), message: 'boom' }]);

    expect(groups.map((g) => [g.title, g.rows.map((r) => [r.label, r.kind])])).toEqual([
      ['Nixos Configurations', [['b', 'failed'], ['a', 'build'], ['c', 'build']]],
    ]);
  });

  it('Sets with an attribute that failed to evaluate go before sets without one.', () => {
    const groups = groupEntryPoints([ep('checks.x86_64-linux.fmt')], [{ eval: 'packages.x86_64-linux.hello', message: 'boom' }]);

    expect(groups.map((g) => g.title)).toEqual(['Packages', 'Checks']);
  });

  it('orders failed rows first, then blocked, then running, then the rest, and their set before sets without them', () => {
    const built = (attr: string, build_status: EntryPointSummary['build_status']) => ({ ...ep(attr), build_status }) as EntryPointSummary;
    const groups = groupEntryPoints([
      built('checks.x86_64-linux.fmt', 'Completed'),
      built('checks.x86_64-linux.lint', 'DependencyFailed'),
      built('packages.x86_64-linux.done', 'Completed'),
      built('packages.x86_64-linux.blocked', 'DependencyFailed'),
      built('packages.x86_64-linux.compiling', 'Building'),
      built('packages.x86_64-linux.broken', 'FailedPermanent'),
      built('other.x86_64-linux.timeout', 'FailedTimeout'),
    ]);

    expect(groups.map((g) => [g.title, g.rows.map((r) => r.label)])).toEqual([
      ['Packages', ['broken', 'blocked', 'compiling', 'done']],
      ['Other', ['timeout']],
      ['Checks', ['lint', 'fmt']],
    ]);
  });

  it('lists skipped attributes after the built rows of their set', () => {
    const groups = groupEntryPoints([ep('checks.x86_64-linux.fmt'), ep('checks.x86_64-linux.lint')], [], ['checks.x86_64-linux.vm']);

    expect(groups.map((g) => [g.title, g.rows.map((r) => [r.label, r.kind])])).toEqual([
      ['Checks', [['fmt', 'build'], ['lint', 'build'], ['vm', 'skipped']]],
    ]);
  });

  it('drops the system from a failed attribute as from its built siblings', () => {
    const groups = groupEntryPoints([ep('packages.x86_64-linux.ok')], [{ eval: 'packages.x86_64-linux.broken', message: 'boom' }]);

    expect(groups.map((g) => g.rows.map((r) => r.label))).toEqual([['broken', 'ok']]);
  });

  it('names an entry point by itself the way its task page row does', () => {
    expect(getEntryPointShortName('packages.x86_64-linux.ok')).toBe('ok');
    expect(getEntryPointShortName('nixosConfigurations.host.config.system.build.toplevel')).toBe('host.config.system.build.toplevel');
    expect(getEntryPointParentPath('packages.x86_64-linux.ok')).toBe('packages.x86_64-linux');
    expect(getEntryPointParentPath('nixosConfigurations.host.config.system.build.toplevel')).toBe('nixosConfigurations');
    expect(getEntryPointParentPath('hello')).toBe('');
  });

  it('labels a failure that stopped partway down the path by the part it reached', () => {
    const host = (n: string) => ep(`nixosConfigurations.${n}.config.system.build.toplevel`);
    const groups = groupEntryPoints([host('a'), host('c')], [{ eval: 'nixosConfigurations.b.config', message: 'boom' }]);

    expect(groups.map((g) => g.rows.map((r) => r.label))).toEqual([['b.config', 'a', 'c']]);
  });
});
