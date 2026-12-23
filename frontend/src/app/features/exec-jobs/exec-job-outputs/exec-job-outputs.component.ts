/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, DOCUMENT, computed, inject, input, signal } from '@angular/core';
import { toObservable, toSignal } from '@angular/core/rxjs-interop';
import { EMPTY, Observable, catchError, combineLatest, switchMap, take } from 'rxjs';
import { formatBytes, ServerTimestampToLocalDateTimePipe } from '@shared/text';
import { pollWhileTabVisible } from '@shared/paging';
import { UpdatesStoppedWarningComponent } from '@shared/ui';
import { ExecJobsService } from '@core/services/exec-jobs.service';
import type { ExecJobOutputView, ExecJobResponse } from '@core/models';
import { isOpenExecJob } from '../exec-job-status';

const POLL_MS = 2000;

interface PollTarget {
  id: string;
  node?: number;
  open: boolean;
}

const sameTarget = (a: PollTarget, b: PollTarget): boolean => a.id === b.id && a.node === b.node && a.open === b.open;

@Component({
  selector: 'app-exec-job-outputs',
  standalone: true,
  imports: [ServerTimestampToLocalDateTimePipe, UpdatesStoppedWarningComponent],
  templateUrl: './exec-job-outputs.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrls: ['../../../shared/log/log-sidebar.scss', './exec-job-outputs.component.scss'],
})
export class ExecJobOutputsComponent {
  private execJobs = inject(ExecJobsService);
  private document = inject(DOCUMENT);

  job = input.required<ExecJobResponse>();
  node = input<number>();

  private target = computed<PollTarget>(
    () => ({ id: this.job().id, node: this.node(), open: isOpenExecJob(this.job().status) }),
    { equal: sameTarget },
  );

  pollingStopReason = signal<string | null>(null);
  retryCount = signal(0);

  outputs = toSignal(combineLatest([toObservable(this.target), toObservable(this.retryCount)]).pipe(switchMap(([target]) => this.watch(target))), {
    initialValue: [] as ExecJobOutputView[],
  });

  protected readonly size = formatBytes;

  url(path: string): string {
    return this.execJobs.outputUrl(this.job().id, path, this.node());
  }

  private watch({ id, node, open }: PollTarget): Observable<ExecJobOutputView[]> {
    this.pollingStopReason.set(null);
    const answers = pollWhileTabVisible(this.document, POLL_MS, () => this.execJobs.outputs(id, node));
    return (open ? answers : answers.pipe(take(1))).pipe(
      catchError((error: Error) => {
        this.pollingStopReason.set(error.message);
        return EMPTY;
      }),
    );
  }
}
