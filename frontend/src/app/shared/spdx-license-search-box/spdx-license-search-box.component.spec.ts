/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { OverlayContainer } from '@angular/cdk/overlay';
import { TestBed } from '@angular/core/testing';
import { preloadLicenseLists } from './license-lists-loader.testing';
import { SpdxLicenseSearchBox } from './spdx-license-search-box.component';

const custom = [{ license_ref: 'LicenseRef-acme-Firmware', name: 'Acme firmware license' }];

async function setup(inputs: Record<string, unknown> = {}) {
  TestBed.configureTestingModule({ imports: [SpdxLicenseSearchBox] });
  const fixture = TestBed.createComponent(SpdxLicenseSearchBox);
  for (const [name, value] of Object.entries({ customLicenses: custom, ...inputs })) fixture.componentRef.setInput(name, value);
  fixture.detectChanges();
  const box = fixture.componentInstance;
  const field = fixture.nativeElement.querySelector('input') as HTMLInputElement;
  const overlay = TestBed.inject(OverlayContainer).getContainerElement();
  const options = () => [...overlay.querySelectorAll<HTMLElement>('[role=option]')];
  const labels = () => options().map((option) => option.firstChild?.textContent?.trim() ?? '');
  const settle = async () => {
    await vi.waitFor(() => {
      fixture.detectChanges();
      if (!box['known']()) throw new Error('lists are loading');
    });
    await fixture.whenStable();
    fixture.detectChanges();
  };
  const type = async (text: string) => {
    field.value = text;
    field.dispatchEvent(new Event('input'));
    fixture.detectChanges();
    await settle();
  };
  return { fixture, box, field, options, labels, settle, type, text: () => fixture.nativeElement.textContent as string };
}

describe('SpdxLicenseSearchBox', () => {
  beforeAll(preloadLicenseLists, 60_000);

  it('finds SPDX ids first, then ScanCode ones', async () => {
    const { type, labels } = await setup();
    await type('zlib');
    const ids = labels();
    const firstScancode = ids.findIndex((id) => id.startsWith('LicenseRef-scancode-'));
    expect(ids[0]).toBe('Zlib');
    expect(firstScancode).toBeGreaterThan(0);
    expect(ids.slice(0, firstScancode).some((id) => id.startsWith('LicenseRef-'))).toBe(false);
  });

  it('offers an own license only after both lists', async () => {
    const { type, labels, options, box, field, fixture } = await setup();
    const created = vi.fn();
    box.createCustomLicense.subscribe(created);
    await type('zli');
    expect(labels().at(-1)).toBe('Create your own license');
    expect(labels().filter((label) => label === 'Create your own license')).toHaveLength(1);
    options().at(-1)?.click();
    fixture.detectChanges();
    expect(created).toHaveBeenCalledWith('zli');
    expect(field.value).toBe('zli');
    expect(box.expression()).toBe('');
  });

  it('offers no own license when the page cannot create one', async () => {
    const { type, labels } = await setup({ canCreateCustomLicense: false });
    await type('zlib');
    expect(labels()).not.toContain('Create your own license');
  });

  it('replaces only the last license of an expression', async () => {
    const { type, options, box, field, fixture } = await setup();
    await type('MIT OR apache-2');
    options()[0].click();
    fixture.detectChanges();
    expect(field.value).toBe('MIT OR Apache-2.0');
    expect(box.expression()).toBe('MIT OR Apache-2.0');
  });

  it('offers a license with an exception', async () => {
    const { type, labels, options, box, field, fixture } = await setup();
    await type('GPL-2.0-only WITH linux');
    expect(labels()).toEqual(['GPL-2.0-only WITH Linux-syscall-note', 'Create your own license']);
    await type('gpl-2.0-only with linux-syscall-note');
    expect(labels()).toEqual(['GPL-2.0-only WITH Linux-syscall-note', 'Create your own license']);
    options()[0].click();
    fixture.detectChanges();
    expect(field.value).toBe('GPL-2.0-only WITH Linux-syscall-note');
    expect(box.expression()).toBe('GPL-2.0-only WITH Linux-syscall-note');
  });

  it('offers a whole valid expression first and only once', async () => {
    const { type, labels } = await setup();
    await type('mit or apache-2.0');
    expect(labels()[0]).toBe('MIT OR Apache-2.0');
    expect(labels().filter((label) => label.toLowerCase() === 'mit or apache-2.0')).toHaveLength(1);
  });

  it('offers a whole valid expression that ends with a closing bracket', async () => {
    const { type, labels, options, box, fixture } = await setup();
    await type('mit and (gpl-2.0-only with linux-syscall-note)');
    expect(labels()).toEqual(['MIT AND (GPL-2.0-only WITH Linux-syscall-note)', 'Create your own license']);
    options()[0].click();
    fixture.detectChanges();
    expect(box.expression()).toBe('MIT AND (GPL-2.0-only WITH Linux-syscall-note)');
    await type('(MIT OR Apache-2.0)');
    expect(labels()).toEqual(['(MIT OR Apache-2.0)', 'Create your own license']);
    await type('MIT)');
    expect(labels()).toEqual([]);
  });

  it('shows the name of a license only below this license, not below a whole expression', async () => {
    const { type, options } = await setup();
    const optionTexts = () => options().map((option) => option.textContent?.replace(/\s+/g, ' ').trim());
    await type('MIT');
    expect(optionTexts()[0]).toContain('MIT License');
    await type('GPL-2.0-only WITH Classpath-exception-2.0 OR MIT');
    expect(optionTexts()[0]).toBe('GPL-2.0-only WITH Classpath-exception-2.0 OR MIT');
  });

  it('reads A OR B typed by hand, marks the wrong part', async () => {
    const { type, box, field, fixture, text } = await setup();
    await type('mit or apache-2.0');
    expect(box.expression()).toBe('MIT OR Apache-2.0');
    await type('MIT OR Apache2');
    expect(box.expression()).toBe('');
    expect(fixture.nativeElement.querySelector('mark')).toBeNull();
    field.dispatchEvent(new Event('focusout', { bubbles: true }));
    fixture.detectChanges();
    expect(fixture.nativeElement.querySelector('mark')?.textContent).toBe('Apache2');
    expect(text()).toContain('is not a known license');
  });

  it('shows a saved expression and keeps an unfinished text in typedText', async () => {
    const { field, box, type, settle } = await setup({ expression: 'ISC AND OpenSSL' });
    await settle();
    expect(box.expression()).toBe('ISC AND OpenSSL');
    expect(field.value).toBe('ISC AND OpenSSL');
    await type('ISC AND Ope');
    expect(box.typedText()).toBe('ISC AND Ope');
    expect(box.expression()).toBe('');
  });
});
