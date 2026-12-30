/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, signal } from '@angular/core';
import { ComponentFixture, TestBed } from '@angular/core/testing';
import { FormsModule } from '@angular/forms';
import { By } from '@angular/platform-browser';
import { FormFieldComponent } from '@gradient/ui/ui';
import { WildcardPatternEditorComponent } from './wildcard-pattern-editor.component';

@Component({
  standalone: true,
  imports: [FormsModule, FormFieldComponent, WildcardPatternEditorComponent],
  template: `
    <gr-form-field label="Flake outputs to build" for="wildcard" [invalid]="showsError()" error="Broken pattern">
      <app-wildcard-pattern-editor inputId="wildcard" [selectsAttributes]="selectsAttributes()" [(ngModel)]="wildcard" (patternInputEnter)="enterCount = enterCount + 1" />
    </gr-form-field>`,
})
class HostComponent {
  wildcard = 'packages.x86_64-linux.*, !packages.x86_64-linux.docs';
  showsError = signal(false);
  selectsAttributes = signal(false);
  enterCount = 0;
}

describe('WildcardPatternEditorComponent', () => {
  let fixture: ComponentFixture<HostComponent>;

  const root = () => fixture.nativeElement as HTMLElement;
  const paths = () => Array.from(root().querySelectorAll<HTMLInputElement>('input')).map((input) => input.value);
  const modes = () => Array.from(root().querySelectorAll('.wildcard-pattern-editor__mode')).map((button) => button.getAttribute('aria-pressed'));
  const type = async (index: number, value: string) => {
    const input = root().querySelectorAll<HTMLInputElement>('input')[index];
    input.value = value;
    input.dispatchEvent(new Event('input'));
    fixture.detectChanges();
    await fixture.whenStable();
  };

  beforeEach(async () => {
    fixture = TestBed.createComponent(HostComponent);
    fixture.detectChanges();
    await fixture.whenStable();
    fixture.detectChanges();
  });

  it('shows one row per pattern with exclusions as skip rows', () => {
    expect(paths()).toEqual(['packages.x86_64-linux.*', 'packages.x86_64-linux.docs']);
    expect(modes()).toEqual(['false', 'true']);
    expect(root().querySelector('input')?.id).toBe('wildcard');
  });

  it('warns about a list of skip patterns only and about a repeated pattern', async () => {
    const hint = () => root().querySelector('.wildcard-pattern-editor__hint')?.textContent;
    expect(hint()).toBeUndefined();
    await type(0, '!packages.x86_64-linux.hello');
    expect(hint()).toBe('Skip patterns alone build nothing. Add a Build pattern.');
    root().querySelectorAll<HTMLButtonElement>('.wildcard-pattern-editor__mode')[1].click();
    fixture.detectChanges();
    await type(1, 'packages.x86_64-linux.hello');
    expect(hint()).toBeUndefined();
    root().querySelectorAll<HTMLButtonElement>('.wildcard-pattern-editor__mode')[0].click();
    fixture.detectChanges();
    expect(hint()).toBe('Pattern 2: duplicate of pattern 1.');
  });

  it('labels the rows Include and Exclude in a list of attributes for a rule', async () => {
    fixture.componentInstance.selectsAttributes.set(true);
    fixture.detectChanges();
    const labels = () => Array.from(root().querySelectorAll('.wildcard-pattern-editor__mode')).map((button) => button.textContent?.replace(/^\s*(add|remove)/, '').trim());
    expect(labels()).toEqual(['Include', 'Exclude']);
    await type(0, '!packages.x86_64-linux.hello');
    expect(labels()).toEqual(['Exclude', 'Exclude']);
    expect(root().querySelector('.wildcard-pattern-editor__hint')?.textContent).toBe('Exclude patterns alone match nothing. Add an Include pattern.');
  });

  it('names every row that the form field label does not name', async () => {
    await type(1, 'packages.#');
    const inputs = root().querySelectorAll<HTMLInputElement>('input');
    expect(inputs[1].id).toBe('wildcard');
    expect(inputs[1].getAttribute('aria-label')).toBeNull();
    expect(inputs[0].getAttribute('aria-label')).toBe('Pattern 1');
  });

  it('writes the rows back as one comma-separated wildcard', async () => {
    await type(0, 'checks.x86_64-linux.*');
    expect(fixture.componentInstance.wildcard).toBe('checks.x86_64-linux.*,!packages.x86_64-linux.docs');
  });

  it('turns a leading ! into a skip row', async () => {
    await type(0, '!packages.x86_64-linux.big');
    expect(paths()[0]).toBe('packages.x86_64-linux.big');
    expect(modes()[0]).toBe('true');
    expect(fixture.componentInstance.wildcard).toBe('!packages.x86_64-linux.big,!packages.x86_64-linux.docs');
  });

  it('splits a pasted comma-separated wildcard into rows', async () => {
    await type(0, 'a.*, !a.b,c.**');
    expect(paths()).toEqual(['a.*', 'a.b', 'c.**', 'packages.x86_64-linux.docs']);
    expect(modes()).toEqual(['false', 'true', 'false', 'true']);
  });

  it('toggles a row between build and skip', async () => {
    root().querySelector<HTMLButtonElement>('.wildcard-pattern-editor__mode')!.click();
    fixture.detectChanges();
    expect(fixture.componentInstance.wildcard).toBe('!packages.x86_64-linux.*,!packages.x86_64-linux.docs');
  });

  it('removes a row and ignores empty rows', async () => {
    root().querySelectorAll<HTMLButtonElement>('.wildcard-pattern-editor__remove')[1].click();
    fixture.detectChanges();
    expect(fixture.componentInstance.wildcard).toBe('packages.x86_64-linux.*');
    root().querySelector<HTMLButtonElement>('button[grButton]')!.click();
    fixture.detectChanges();
    expect(paths()).toEqual(['packages.x86_64-linux.*', '']);
    expect(fixture.componentInstance.wildcard).toBe('packages.x86_64-linux.*');
  });

  it('marks only the broken row invalid and ties the error message to it', async () => {
    await type(1, 'packages.*');
    fixture.componentInstance.showsError.set(true);
    await fixture.whenStable();
    const [first, second] = Array.from(root().querySelectorAll<HTMLInputElement>('input'));
    expect(first.getAttribute('aria-invalid')).toBe('false');
    expect(second.getAttribute('aria-invalid')).toBe('true');
    expect(second.id).toBe('wildcard');
    expect(second.getAttribute('aria-describedby')).toContain('wildcard-message');
  });

  it('reports Enter in a pattern input but not on the editor buttons', () => {
    const enter = (element: Element) => element.dispatchEvent(new KeyboardEvent('keyup', { key: 'Enter', bubbles: true }));
    enter(root().querySelector('button[grButton]')!);
    enter(root().querySelector('.wildcard-pattern-editor__remove')!);
    expect(fixture.componentInstance.enterCount).toBe(0);
    enter(root().querySelector('input')!);
    expect(fixture.componentInstance.enterCount).toBe(1);
  });

  it('hides the remove and add buttons while read-only', () => {
    fixture.debugElement.query(By.directive(WildcardPatternEditorComponent)).componentInstance.setDisabledState(true);
    fixture.detectChanges();
    expect(root().querySelector('.wildcard-pattern-editor__remove')).toBeNull();
    expect(root().querySelector('button[grButton]')).toBeNull();
    expect(paths()).toEqual(['packages.x86_64-linux.*', 'packages.x86_64-linux.docs']);
  });
});
