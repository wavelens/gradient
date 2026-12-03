/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { StatCardComponent } from './stat-card.component';

describe('gr-stat-card', () => {
  beforeEach(() => TestBed.configureTestingModule({ providers: [provideRouter([])] }));

  async function render(inputs: Record<string, unknown>) {
    const fixture = TestBed.createComponent(StatCardComponent);
    for (const [k, v] of Object.entries(inputs)) fixture.componentRef.setInput(k, v);
    fixture.detectChanges();
    await fixture.whenStable();
    return fixture.nativeElement as HTMLElement;
  }

  it('renders value and label', async () => {
    const root = await render({ icon: 'inbox', value: 12, label: 'Queued' });
    expect(root.textContent).toContain('12');
    expect(root.textContent).toContain('Queued');
  });

  it('renders a string value unchanged', async () => {
    expect((await render({ icon: 'inbox', value: 'n/a', label: 'Queued' })).textContent).toContain('n/a');
  });

  it('drops the icon block when no icon is given', async () => {
    const root = await render({ value: 12, label: 'Queued' });
    expect(root.querySelector('.stat-icon')).toBeNull();
    expect(root.textContent).toContain('Queued');
  });

  it('renders the icon ligature', async () => {
    const root = await render({ icon: 'inbox', value: 1, label: 'A' });
    expect(root.querySelector('.material-symbols-outlined')?.textContent).toContain('inbox');
  });

  it('sizes the value font by its character count so a long value fits without an ellipsis', async () => {
    const value = (await render({ value: '128 / 128', label: 'Worker slots' })).querySelector<HTMLElement>('.stat-value')!;
    expect(value.style.getPropertyValue('--stat-value-char-count')).toBe('9');
  });

  it('marks the card compact on request', async () => {
    expect((await render({ value: 1, label: 'A' })).querySelector('.stat-card.compact')).toBeNull();
    expect((await render({ value: 1, label: 'A', compact: true })).querySelector('.stat-card.compact')).not.toBeNull();
  });

  it('holds a value that has not arrived with a placeholder and keeps the label', async () => {
    const root = await render({ value: null, label: 'Queued' });
    expect(root.querySelector('.stat-value gr-skeleton')).not.toBeNull();
    expect(root.querySelector('.stat-label')?.textContent).toContain('Queued');
  });

  it('render an info button with explanation when valueExplanation is set', async () => {
    const valueExplanation = 'Jobs in the scheduler queue that wait for a worker.';
    const [first, second] = [await render({ value: 12, label: 'Queued', valueExplanation }), await render({ value: 3, label: 'Running', valueExplanation })];
    const button = first.querySelector('.stat-label + button')!;
    document.body.append(first, second);

    expect(first.querySelector('.stat-label')?.textContent?.trim()).toBe('Queued');
    expect(button.getAttribute('aria-label')).toBe('About Queued');
    expect(document.getElementById(button.getAttribute('aria-describedby')!)?.textContent).toBe(valueExplanation);
    expect(second.querySelector('button')?.getAttribute('aria-describedby')).not.toBe(button.getAttribute('aria-describedby'));

    button.dispatchEvent(new FocusEvent('focus'));
    expect(document.querySelector('.gr-tooltip')?.textContent).toContain(valueExplanation);
    button.dispatchEvent(new FocusEvent('blur'));
  });

  it('does not render the info button when valueExplanation is missing', async () => {
    expect((await render({ value: 12, label: 'Queued' })).querySelector('button')).toBeNull();
  });
});

