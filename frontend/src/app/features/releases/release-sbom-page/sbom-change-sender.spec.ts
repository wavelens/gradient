/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Subject, defer, of } from 'rxjs';
import { vi } from 'vitest';
import type { ManufacturerResponse, PublishedSbom, ReleaseSbomResponse, SaveAnswersResponse } from '@core/models';
import { type AdditionalChangeKeyValues, SbomChangeSender } from './sbom-change-sender';
import { buildOpenQuestion, buildPackageRow, buildPublishedSbomVersion, buildSaveAnswersReply, buildSbomPage } from './sbom-page.testing';

const firstPage = { evaluation: 'e1', change_key: 'k1' };
const secondPage = { evaluation: 'e2', change_key: 'k2' };
const values: AdditionalChangeKeyValues = { productName: 'gateway', releaseVersion: '2.4.0', publishedVersion: 1, manufacturer: { name: 'Acme GmbH', contact: null, managed: false } };

function setup() {
  const reply = () => vi.fn(() => of<SaveAnswersResponse>(buildSaveAnswersReply()));
  const api = { saveAnswers: reply(), undoAnswers: reply(), uploadContents: reply(), publishReleaseSbom: vi.fn(() => of<PublishedSbom>(buildPublishedSbomVersion())) };
  const sender = new SbomChangeSender(api, 'r1');
  sender.storeLoadedPage(buildSbomPage(firstPage), values);
  return { api, sender };
}

describe('SbomChangeSender', () => {
  it('sends the evaluation and the key of the shown page with every change', () => {
    const { api, sender } = setup();
    const file = new File(['ring 0.17.8'], 'a.lock');
    sender.markNewestPublishableStateAsShown();
    sender.saveAnswers({ answers: [], other_release_ids: ['r0'] }).subscribe();
    sender.undoAnswers('g1').subscribe();
    sender.uploadContents({ file, package: 'gateway@2.4.0', question: 'a.lock' }).subscribe();
    sender.publish({ reason: null, commit: '3f9c1aa' }).subscribe();
    expect(api.saveAnswers).toHaveBeenCalledExactlyOnceWith('r1', { answers: [], other_release_ids: ['r0'], ...firstPage });
    expect(api.undoAnswers).toHaveBeenCalledExactlyOnceWith('r1', 'g1', firstPage);
    expect(api.uploadContents).toHaveBeenCalledExactlyOnceWith('r1', { file, package: 'gateway@2.4.0', question: 'a.lock', ...firstPage });
    expect(api.publishReleaseSbom).toHaveBeenCalledExactlyOnceWith('r1', { reason: null, commit: '3f9c1aa', ...firstPage });
  });

  it('a change prepared earlier sends the newest key', () => {
    const { api, sender } = setup();
    const undo = sender.undoAnswers('g1');
    sender.storeLoadedPage(buildSbomPage(secondPage), values);
    undo.subscribe();
    expect(api.undoAnswers).toHaveBeenCalledExactlyOnceWith('r1', 'g1', secondPage);
  });

  it('knows that a page arrived while a change waited for its reply', () => {
    const { api, sender } = setup();
    const reply = new Subject<SaveAnswersResponse>();
    api.saveAnswers.mockReturnValue(reply);
    sender.saveAnswers({ answers: [] }).subscribe();
    expect(sender.pageReloadedWhileChangePending).toBe(false);
    sender.storeLoadedPage(buildSbomPage(firstPage), values);
    expect(sender.pageReloadedWhileChangePending).toBe(true);
    sender.saveAnswers({ answers: [] }).subscribe();
    expect(sender.pageReloadedWhileChangePending).toBe(false);
  });

  it('runs changes one after another, also after a failed and a cancelled one', () => {
    const { sender } = setup();
    const changes = [1, 2, 3, 4].map(() => new Subject<number>());
    const results: string[] = [];
    const [, , cancelled] = changes.map((change, index) =>
      sender.runChangeAfterEarlierChanges(change).subscribe({ next: () => results.push(`${index} done, ${changes[index + 1]?.observed}`), error: () => results.push(`${index} failed`) }));
    const running = () => changes.map(({ observed }) => observed);
    expect(running()).toEqual([true, false, false, false]);
    cancelled.unsubscribe();
    expect(running()).toEqual([true, false, false, false]);
    changes[0].next(1);
    expect(running()).toEqual([false, true, false, false]);
    changes[1].error(new Error('refused'));
    expect(running()).toEqual([false, false, false, true]);
    changes[3].next(1);
    expect(results).toEqual(['0 done, false', '1 failed', '3 done, undefined']);
  });

  it('publishes a newer page only after the dialog has shown it', () => {
    const { api, sender } = setup();
    sender.markNewestPublishableStateAsShown();
    sender.storeLoadedPage(buildSbomPage(secondPage), values);
    sender.publish({ commit: '3f9c1aa' }).subscribe();
    expect(api.publishReleaseSbom).toHaveBeenLastCalledWith('r1', { commit: '3f9c1aa', ...firstPage });
    sender.markNewestPublishableStateAsShown();
    sender.publish({ commit: '3f9c1aa' }).subscribe();
    expect(api.publishReleaseSbom).toHaveBeenLastCalledWith('r1', { commit: '3f9c1aa', ...secondPage });
  });

  it.each([
    ['only own changes', false, false, 'k3', false],
    ['also changes of others', true, false, 'k1', true],
    ['only own changes after an unseen page', false, true, 'k1', false],
  ])('a save while the dialog is open with %s', (_name, all_packages_returned, hasUnseenPage, sentKey, needsFullReload) => {
    const { api, sender } = setup();
    sender.markNewestPublishableStateAsShown();
    if (hasUnseenPage) sender.storeLoadedPage(buildSbomPage({ change_key: 'k2' }), values);
    sender.mergeReplyIntoNewestPage(buildSaveAnswersReply({ change_key: 'k3', all_packages_returned }));
    sender.publish({ commit: '3f9c1aa' }).subscribe();
    expect(api.publishReleaseSbom).toHaveBeenCalledExactlyOnceWith('r1', { commit: '3f9c1aa', evaluation: 'e1', change_key: sentKey });
    expect(sender.needsFullReload).toBe(needsFullReload);
  });

  it.each<[string, (sender: SbomChangeSender) => void]>([
    ['a reply with changes of others', (sender) => sender.mergeReplyIntoNewestPage(buildSaveAnswersReply({ change_key: 'k2', all_packages_returned: true }))],
    ['a page without the other values', (sender) => sender.storeLoadedPage(buildSbomPage({ change_key: 'k2' }))],
  ])('%s is sent with saves but not published until all values are loaded', (_name, storeNewerPage) => {
    const { api, sender } = setup();
    const publish = () => {
      sender.markNewestPublishableStateAsShown();
      sender.publish({ commit: '3f9c1aa' }).subscribe();
      return (api.publishReleaseSbom.mock.calls.at(-1) as unknown as [string, { change_key: string }])[1].change_key;
    };
    storeNewerPage(sender);
    sender.saveAnswers({ answers: [] }).subscribe();
    expect(api.saveAnswers).toHaveBeenLastCalledWith('r1', { answers: [], evaluation: 'e1', change_key: 'k2' });
    expect(publish()).toBe('k1');
    sender.mergeReplyIntoNewestPage(buildSaveAnswersReply({ change_key: 'k3' }));
    expect(publish()).toBe('k1');
    sender.storeLoadedPage(buildSbomPage({ change_key: 'k3' }), values);
    expect(publish()).toBe('k3');
  });

  it('publishes nothing before a dialog has shown a loaded release', () => {
    const { api, sender } = setup();
    const failed = vi.fn();
    sender.publish({ commit: '3f9c1aa' }).subscribe({ error: failed });
    expect(failed).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ code: 'release_changed_meanwhile' }));
    expect(api.publishReleaseSbom).not.toHaveBeenCalled();
  });

  describe('saving the manufacturer before publishing', () => {
    const company = { ...buildPackageRow('gateway@2.4.0'), from_product_settings: true };
    const creator = buildOpenQuestion({ package: 'zlib@1.3', field: 'creator', kind: { type: 'missing_creator' }, suggestions: [{ value: 'zlib', found_in: 'nixpkgs: zlib-ng', invalid_spdx_expression: false }] });
    const makerQuestion = buildOpenQuestion({ package: 'product', field: 'creator', kind: { type: 'manufacturer' } });
    const before = buildSbomPage({ ...firstPage, packages: [{ ...company, creator: null }, buildPackageRow('zlib@1.3')], questions: [makerQuestion, creator] });
    const after = buildSbomPage({
      ...firstPage,
      change_key: 'k2',
      packages: [{ ...company, creator: 'Acme GmbH' }, buildPackageRow('zlib@1.3')],
      questions: [{ ...creator, suggestions: [{ value: 'Acme GmbH', found_in: 'manufacturer', invalid_spdx_expression: false }, ...creator.suggestions], suggestions_differ: true }],
    });

    const manufacturer: ManufacturerResponse = { name: 'Acme GmbH', contact: 'info@acme.example', managed: false };

    function saveWhile(first: ReleaseSbomResponse, second: ReleaseSbomResponse, valuesAfterSave: Partial<AdditionalChangeKeyValues> = {}) {
      const { api, sender } = setup();
      const states: [ReleaseSbomResponse, AdditionalChangeKeyValues][] = [[first, values], [second, { ...values, manufacturer, ...valuesAfterSave }]];
      let loads = 0;
      const save = vi.fn(() => of(manufacturer));
      const failed = vi.fn();
      sender.storeLoadedPage(before, values);
      sender.markNewestPublishableStateAsShown();
      sender.saveManufacturerIfReleaseUnchanged(save, defer(() => of(sender.storeLoadedPage(...states[loads++])))).subscribe({ error: failed });
      sender.publish({ commit: '3f9c1aa' }).subscribe();
      return { save, failed, sentKey: api.publishReleaseSbom.mock.calls.map((call: unknown[]) => (call[1] as { change_key: string }).change_key)[0] };
    }

    it('continues when only values of the manufacturer differ', () => {
      const { save, failed, sentKey } = saveWhile({ ...before }, after);
      expect(save).toHaveBeenCalledTimes(1);
      expect(failed).not.toHaveBeenCalled();
      expect(sentKey).toBe('k2');
    });

    it('does not save when the release changed before', () => {
      const { save, failed, sentKey } = saveWhile({ ...before, change_key: 'k5' }, after);
      expect(save).not.toHaveBeenCalled();
      expect(failed).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ code: 'release_changed_meanwhile' }));
      expect(sentKey).toBe('k1');
    });

    it.each<[string, Partial<ReleaseSbomResponse>]>([
      ['evaluation', { evaluation: 'e2' }],
      ['license of the product', { product_license: 'MIT' }],
      ['package', { packages: [...after.packages, buildPackageRow('ring@0.17.8')] }],
      ['license', { packages: after.packages.map((row) => ({ ...row, license: 'ISC' })) }],
      ['creator from the product settings', { packages: [{ ...company, creator: 'Other Ltd' }, after.packages[1]] }],
      ['question', { questions: [] }],
      ['suggestion', { questions: [{ ...creator, suggestions: [{ value: 'Jean', found_in: 'README', invalid_spdx_expression: false }] }] }],
    ])('refuses when the %s changed at the same time', (_name, changes) => {
      const { save, failed, sentKey } = saveWhile({ ...before }, { ...after, ...changes });
      expect(save).toHaveBeenCalledTimes(1);
      expect(failed).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ code: 'release_changed_meanwhile' }));
      expect(sentKey).toBe('k1');
    });

    it.each<[string, Partial<AdditionalChangeKeyValues>]>([
      ['product name', { productName: 'renamed' }],
      ['release version', { releaseVersion: '2.4.1' }],
      ['published version', { publishedVersion: 2 }],
      ['name of the manufacturer', { manufacturer: { ...manufacturer, name: 'Other Ltd' } }],
      ['contact', { manufacturer: { ...manufacturer, contact: 'other@acme.example' } }],
      ['security contact', { manufacturer: { ...manufacturer, security_contact: 'security@acme.example' } }],
      ['signing cache', { manufacturer: { ...manufacturer, signing_cache: 'main' } }],
    ])('refuses when the %s next to the page changed at the same time', (_name, changes) => {
      const { failed, sentKey } = saveWhile({ ...before }, after, changes);
      expect(failed).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ code: 'release_changed_meanwhile' }));
      expect(sentKey).toBe('k1');
    });
  });
});
