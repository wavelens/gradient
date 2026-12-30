/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { Subject } from 'rxjs';
import type { LockFilePreview, TextLockReadSettings } from '@core/models';
import { ApiError } from '@core/services/api.service';
import { SbomApiService } from '@core/services/sbom-api.service';
import { LockFileColumnMeaningChooser } from './lock-file-column-meaning-chooser.component';

const guess: TextLockReadSettings = { separator: { text: '|' }, columns: ['name', 'version'], comment_prefixes: ['#'], dependency_line_prefix: null, ecosystem: null, without_versions: false };

const preview = (fields: Partial<LockFilePreview> = {}): LockFilePreview => ({
  lines: Array.from({ length: 50 }, (_, index) => `package-${index} | 1.${index}`),
  packages: [],
  package_count: 214,
  unread_lines: [],
  error: null,
  guess,
  ...fields,
});

function setup(saved: TextLockReadSettings | null = null) {
  vi.useFakeTimers();
  const requests: { settings?: TextLockReadSettings | null; answer: Subject<LockFilePreview> }[] = [];
  const api = {
    previewLockFile: vi.fn((_release: string, request: { settings?: TextLockReadSettings | null }) => {
      const answer = new Subject<LockFilePreview>();
      requests.push({ settings: request.settings, answer });
      return answer;
    }),
  };
  TestBed.configureTestingModule({ imports: [LockFileColumnMeaningChooser], providers: [{ provide: SbomApiService, useValue: api }] });
  const fixture = TestBed.createComponent(LockFileColumnMeaningChooser);
  fixture.componentRef.setInput('file', { release: 'r1', package: 'gateway@2.4.0', path: 'custom.lock' });
  fixture.componentRef.setInput('settings', saved);
  fixture.detectChanges();
  const chooser = fixture.componentInstance;
  const element = fixture.nativeElement as HTMLElement;
  const answer = (index: number, fields?: Partial<LockFilePreview>) => {
    requests[index].answer.next(preview(fields));
    fixture.detectChanges();
  };
  const change = (changes: Partial<TextLockReadSettings>) => {
    chooser['change'](changes);
    fixture.detectChanges();
  };
  const wait = (milliseconds: number) => {
    vi.advanceTimersByTime(milliseconds);
    fixture.detectChanges();
  };
  const replace = (settings: TextLockReadSettings) => {
    fixture.componentRef.setInput('settings', settings);
    fixture.detectChanges();
  };
  const openFile = (path: string) => {
    fixture.componentRef.setInput('file', { release: 'r1', package: 'gateway@2.4.0', path });
    fixture.detectChanges();
  };
  return { chooser, element, requests, answer, change, wait, replace, openFile, text: () => element.textContent?.replace(/\s+/g, ' ') ?? '' };
}

describe('LockFileColumnMeaningChooser', () => {
  afterEach(() => vi.useRealTimers());

  it('shows 50 lines, guess applied', () => {
    const { chooser, element, answer, text } = setup();
    answer(0);
    expect(element.querySelectorAll('tbody tr')).toHaveLength(50);
    expect(chooser.settings()).toEqual(guess);
    expect(text()).toContain('214 packages found, every line read');
  });

  it('updates 214 packages found on each change', () => {
    const { requests, answer, change, wait, text } = setup();
    answer(0);
    change({ columns: ['name', 'ignore'] });
    change({ columns: ['name', 'license'], without_versions: true });
    wait(299);
    expect(requests).toHaveLength(1);
    wait(1);
    expect(requests).toHaveLength(2);
    expect(requests[1].settings?.columns).toEqual(['name', 'license']);
    answer(1, { package_count: 12 });
    expect(text()).toContain('12 packages found, every line read');
  });

  it('reads the file again when other columns are set from outside', () => {
    const { requests, answer, replace, text } = setup();
    answer(0);
    const { columns } = guess;
    replace({ ...guess, columns: ['version', 'name'] });
    expect(requests).toHaveLength(2);
    expect(requests[1].settings?.columns).toEqual(['version', 'name']);
    answer(1, { package_count: 2 });
    expect(text()).toContain('2 packages found, every line read');
    replace({ ...guess, columns: ['ignore'] });
    expect(requests).toHaveLength(2);
    replace({ ...guess, columns });
    expect(requests).toHaveLength(3);
  });

  it('shows the file when it opens with columns that cannot be saved', () => {
    const invalid: TextLockReadSettings = { ...guess, columns: ['ignore', 'version'] };
    const { chooser, element, requests, answer, change, wait, text } = setup(invalid);
    expect(requests.map(({ settings }) => settings)).toEqual([null]);
    answer(0);
    expect(element.querySelectorAll('tbody tr')).toHaveLength(50);
    expect(chooser.settings()).toEqual(invalid);
    expect(text()).toContain('Choose which column is the name');
    change({ columns: ['name', 'version'] });
    wait(300);
    expect(requests[1].settings?.columns).toEqual(['name', 'version']);
  });

  it('another file replaces the rows, also with columns that cannot be saved', () => {
    const { element, requests, answer, change, openFile, text } = setup();
    answer(0);
    change({ columns: ['ignore', 'version'] });
    openFile('other.lock');
    expect(text()).toContain('Reading the file');
    expect(element.querySelectorAll('tbody tr')).toHaveLength(0);
    expect(requests).toHaveLength(2);
    answer(1, { lines: ['zlib | 1.3'] });
    expect(element.querySelector('tbody')?.textContent).toContain('zlib');
    expect(text()).toContain('Choose which column is the name');
  });

  it('ignores a late answer to earlier columns', () => {
    const { answer, change, wait, text } = setup();
    answer(0);
    change({ columns: ['version', 'name'] });
    wait(300);
    change({ columns: ['name', 'version'] });
    wait(300);
    answer(2, { package_count: 214 });
    answer(1, { package_count: 3 });
    expect(text()).toContain('214 packages found');
  });

  it('names unread lines', () => {
    const { answer, text } = setup();
    answer(0, { package_count: 210, unread_lines: [3, 7, 91] });
    expect(text()).toContain('210 packages found, lines 3, 7 and 91 not read');
  });

  it('cannot be saved without name and version, or This file has no versions', () => {
    const { chooser, answer, change, text } = setup();
    answer(0);
    expect(chooser.saveError()).toBeNull();
    change({ columns: ['name', 'ignore'] });
    expect(chooser.saveError()).toBe('Choose which column is the version');
    expect(text()).toContain('This file has no versions');
    change({ without_versions: true });
    expect(chooser.saveError()).toBeNull();
  });

  it('offers a program while no column has a version, also when the guess found none', () => {
    const { chooser, element, answer, change, text } = setup();
    const button = () => [...element.querySelectorAll('button')].find((candidate) => candidate.textContent?.includes('Use a program'));
    const requested = vi.fn();
    chooser.useProgram.subscribe(requested);
    answer(0, { guess: { ...guess, columns: ['name'], without_versions: true } });
    expect(text()).toContain('A program can read other formats.');
    expect(button()!.compareDocumentPosition(element.querySelector('table')!)).toBe(Node.DOCUMENT_POSITION_FOLLOWING);
    button()!.click();
    expect(requested).toHaveBeenCalledTimes(1);
    change({ columns: ['name', 'version'], without_versions: false });
    expect(button()).toBeUndefined();
    expect(text()).not.toContain('A program can read other formats.');
  });

  it('offers Creator, Name and version and the dependency prefix', () => {
    const { chooser, answer, text } = setup();
    answer(0);
    expect(chooser['meanings'].map(({ label }) => label)).toEqual(['Name', 'Version', 'Name and version', 'License', 'Creator', 'Source', 'Checksum', 'Ignore']);
    chooser['setMeaning'](0, 'name_and_version');
    expect(chooser.settings()?.columns[0]).toEqual({ name_and_version: { separator: '@' } });
    expect(text()).toContain('Dependency lines start with');
  });

  it('Change on a read file opens the saved columns', () => {
    const saved: TextLockReadSettings = { ...guess, columns: ['version', 'name'] };
    const { chooser, requests, answer } = setup(saved);
    expect(requests[0].settings).toEqual(saved);
    answer(0);
    expect(chooser.settings()).toEqual(saved);
  });

  it('keeps the chosen columns when the preview fails', () => {
    const { chooser, requests, answer, change, wait, text } = setup();
    answer(0);
    change({ columns: ['version', 'name'] });
    wait(300);
    requests[1].answer.error(new ApiError('The file is not readable', 404));
    wait(0);
    expect(text()).toContain('The file is not readable');
    expect(chooser.settings()?.columns).toEqual(['version', 'name']);
  });

  it('replaces the error of the server with the error of columns that cannot be saved', () => {
    const { chooser, requests, answer, change, wait, element } = setup();
    const status = () => element.querySelector('[role=status]')!.textContent;
    answer(0);
    change({ columns: ['version', 'name'] });
    wait(300);
    requests[1].answer.error(new ApiError('The file is not readable', 404));
    wait(0);
    expect(status()).toBe('The file is not readable');
    change({ columns: ['version'] });
    expect(chooser.saveError()).toBeTruthy();
    expect(status()).toBe(chooser.saveError());
  });
});
