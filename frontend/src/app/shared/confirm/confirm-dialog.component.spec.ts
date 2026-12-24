/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { Router, provideRouter } from '@angular/router';
import { Observable, Subject, of, throwError } from 'rxjs';
import { links } from '@shared/routing';
import { ApiError } from '@core/services/api.service';
import { NotifyService } from '@core/services/notify.service';
import { ConfirmDialogComponent } from './confirm-dialog.component';
import { ConfirmRequest, ConfirmService } from './confirm.service';

function setup() {
  TestBed.configureTestingModule({ imports: [ConfirmDialogComponent] });
  const fixture = TestBed.createComponent(ConfirmDialogComponent);
  fixture.detectChanges();
  const confirm = TestBed.inject(ConfirmService);
  const panel = () => document.querySelector<HTMLElement>('.gr-dialog');
  const button = (label: string) =>
    Array.from(panel()?.querySelectorAll<HTMLButtonElement>('button') ?? []).find((b) => b.textContent?.trim() === label);
  const ask = <T>(action: ConfirmRequest<T>['action'], isIrreversible = false) => {
    const results: T[] = [];
    let completed = false;
    confirm
      .confirm({
        title: 'Remove member',
        target: 'alice',
        consequence: 'alice loses access to this project.',
        confirmLabel: 'Remove',
        failure: 'Failed to remove the member.',
        isIrreversible,
        action,
      })
      .subscribe({ next: (value) => results.push(value), complete: () => (completed = true) });
    fixture.detectChanges();
    return { results, done: () => completed };
  };
  return { fixture, panel, button, ask };
}

describe('ConfirmDialogComponent', () => {
  it('names the target and the consequence before anything is sent', () => {
    const { panel, ask } = setup();
    const action = vi.fn(() => of('removed'));
    ask(action);
    expect(panel()?.textContent).toContain('Remove member');
    expect(panel()?.textContent).toContain('alice');
    expect(panel()?.textContent).toContain('alice loses access to this project.');
    expect(panel()?.textContent).not.toContain('permanent');
    expect(action).not.toHaveBeenCalled();
  });

  it('ends a permanent action with one fixed sentence', () => {
    const { panel, ask } = setup();
    ask(() => of('removed'), true);
    expect(panel()?.querySelectorAll('p')[1]?.textContent).toBe('alice loses access to this project. This action is permanent.');
  });

  it('sends nothing and completes empty when cancelled', () => {
    const { fixture, panel, button, ask } = setup();
    const action = vi.fn(() => of('removed'));
    const asked = ask(action);
    button('Cancel')!.click();
    fixture.detectChanges();
    expect(action).not.toHaveBeenCalled();
    expect(asked.results).toEqual([]);
    expect(asked.done()).toBe(true);
    expect(panel()).toBeNull();
  });

  it('stays open and locked while the action runs, then closes with its result', () => {
    const { fixture, panel, button, ask } = setup();
    const response = new Subject<string>();
    const asked = ask(() => response);
    button('Remove')!.click();
    fixture.detectChanges();
    panel()!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
    button('Remove')!.click();
    fixture.detectChanges();
    expect(panel()).not.toBeNull();
    expect(panel()!.getAttribute('aria-busy')).toBe('true');

    response.next('removed');
    fixture.detectChanges();
    expect(asked.results).toEqual(['removed']);
    expect(asked.done()).toBe(true);
    expect(panel()).toBeNull();
  });

  it('hands the result over only after the dialog is gone, so callers can navigate', () => {
    const { fixture, panel, button } = setup();
    const panelOpenAtResult: boolean[] = [];
    TestBed.inject(ConfirmService)
      .confirm({ title: 'Delete', target: 'p', consequence: 'Gone.', confirmLabel: 'Delete', failure: 'No.', action: () => of(1) })
      .subscribe(() => panelOpenAtResult.push(panel() !== null));
    fixture.detectChanges();
    button('Delete')!.click();
    fixture.detectChanges();
    expect(panelOpenAtResult).toEqual([false]);
  });

  it('keeps a failure inside the dialog so the user can retry or cancel', () => {
    const { fixture, panel, button, ask } = setup();
    let attempts = 0;
    const asked = ask(() => (++attempts === 1 ? throwError(() => new ApiError('alice is the last admin', 409)) : of('removed')));
    button('Remove')!.click();
    fixture.detectChanges();
    expect(panel()?.textContent).toContain('alice is the last admin');
    expect(asked.done()).toBe(false);

    button('Remove')!.click();
    fixture.detectChanges();
    expect(attempts).toBe(2);
    expect(asked.results).toEqual(['removed']);
  });

  it('closes when the page changes and reports a later failure as a notification', async () => {
    TestBed.configureTestingModule({ imports: [ConfirmDialogComponent], providers: [provideRouter([{ path: '**', children: [] }])] });
    const fixture = TestBed.createComponent(ConfirmDialogComponent);
    const confirm = TestBed.inject(ConfirmService);
    const router = TestBed.inject(Router);
    const failure = vi.spyOn(TestBed.inject(NotifyService), 'failure');
    const response = new Subject<string>();
    const results: string[] = [];
    fixture.detectChanges();
    const button = (label: string) => Array.from(document.querySelectorAll<HTMLButtonElement>('.gr-dialog button')).find((b) => b.textContent?.trim() === label)!;
    const ask = (action: () => Observable<string>) => {
      confirm.confirm({ title: 'Delete', target: 'p', consequence: 'Gone.', confirmLabel: 'Delete', failure: "Couldn't delete p", action })
        .subscribe((value) => results.push(value));
      fixture.detectChanges();
    };

    ask(() => response);
    button('Delete').click();
    await router.navigateByUrl('/?tab=1');
    expect(confirm.pending()).not.toBeNull();
    await router.navigateByUrl('/other');
    fixture.detectChanges();
    expect(confirm.pending()).toBeNull();

    ask(() => of('second'));
    expect(button('Delete').disabled).toBe(false);
    const refused = new ApiError('in use', 409);
    response.error(refused);
    expect(failure).toHaveBeenCalledWith("Couldn't delete p", refused);
    button('Delete').click();
    fixture.detectChanges();
    expect(results).toEqual(['second']);
  });

  it('passes the ticked items to the action and starts the next request without any', () => {
    const { fixture, panel, button } = setup();
    const action = vi.fn(() => of('removed'));
    const ask = () => {
      TestBed.inject(ConfirmService)
        .confirm({
          title: 'Remove member',
          target: 'carol',
          consequence: 'carol loses access.',
          checkGroupsExplanation: 'carol created the keys below.',
          checkGroups: [{ label: 'API Keys', items: [{ value: 'api_key:1', label: 'deploy' }, { value: 'api_key:2', label: 'state', disabled: true }] }],
          confirmLabel: 'Remove',
          action,
        })
        .subscribe();
      fixture.detectChanges();
    };
    ask();
    expect(panel()?.textContent).toContain('carol created the keys below.');
    const [deploy, state] = Array.from(panel()!.querySelectorAll<HTMLInputElement>('input[type="checkbox"]'));
    expect(state.disabled).toBe(true);
    deploy.click();
    fixture.detectChanges();
    button('Remove')!.click();
    fixture.detectChanges();
    expect(action).toHaveBeenLastCalledWith(['api_key:1']);

    ask();
    button('Remove')!.click();
    expect(action).toHaveBeenLastCalledWith([]);
  });

  it('links the consequence to a related page and cancels the action when followed', async () => {
    TestBed.configureTestingModule({ imports: [ConfirmDialogComponent], providers: [provideRouter([{ path: '**', children: [] }])] });
    const fixture = TestBed.createComponent(ConfirmDialogComponent);
    fixture.detectChanges();
    const action = vi.fn(() => of('removed'));
    TestBed.inject(ConfirmService)
      .confirm({
        title: 'Remove member',
        target: 'carol',
        consequence: 'Roles for carol still include View through Alice Team.',
        consequenceLink: { label: 'Open Alice Team', link: links.team('alice-team') },
        confirmLabel: 'Remove',
        failure: "Couldn't delete member",
        action,
      })
      .subscribe();
    fixture.detectChanges();

    const link = document.querySelector<HTMLAnchorElement>('.gr-dialog a');
    expect(link?.textContent).toBe('Open Alice Team');
    expect(link?.getAttribute('href')).toBe('/team/alice-team');
    link!.click();
    await fixture.whenStable();
    fixture.detectChanges();
    expect(TestBed.inject(ConfirmService).pending()).toBeNull();
    expect(action).not.toHaveBeenCalled();
  });
});
