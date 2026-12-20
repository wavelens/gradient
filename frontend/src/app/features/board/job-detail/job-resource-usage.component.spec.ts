/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import * as echarts from 'echarts/core';
import { JobResourceUsageComponent } from './job-resource-usage.component';
import { OverlapCheck, PhaseOverlapSnapshot } from '@core/services/board.service';
import { PhaseMeasurement } from '@core/models';

const buildPhaseMeasurements: PhaseMeasurement[] = [
  { duration_ms: 120_000, avg_millicores: 3500, peak_ram_mb: 6144 },
  { duration_ms: 60_000, avg_millicores: 900, peak_ram_mb: 2048 },
];

const phaseOverlapWithRunningGcc: PhaseOverlapSnapshot = {
  kind: 'phase_overlap',
  worker_cpu_millicores: 8000,
  worker_ram_mb: 16_384,
  duration_ms: 600_000,
  flat_reservation: false,
  peaks: { peak_cpu_millicores: 6000, peak_ram_mb: 12_288, effective_parallel_builds: 2 },
  candidate_steps: [{ at_ms: 0, cpu_millicores: 4000, ram_mb: 8192 }],
  running_builds: [{ dispatched_job: 'dj-gcc', steps: [{ at_ms: 0, cpu_millicores: 2000, ram_mb: 4096 }, { at_ms: 300_000, cpu_millicores: 1000, ram_mb: 2048 }] }],
};

function createFixtureWithPhasesAndOverlap(phases: PhaseMeasurement[], overlap: OverlapCheck | null): ComponentFixture<JobResourceUsageComponent> {
  TestBed.configureTestingModule({ providers: [provideRouter([])] });
  const fixture = TestBed.createComponent(JobResourceUsageComponent);
  fixture.componentRef.setInput('phases', phases);
  fixture.componentRef.setInput('schedulerOverlapCheck', overlap);
  fixture.componentRef.setInput('runningBuildPackages', { 'dj-gcc': 'gcc' });
  fixture.detectChanges();
  return fixture;
}

describe('JobResourceUsageComponent', () => {
  it('offers no At dispatch view without a phase overlap snapshot', () => {
    const el = createFixtureWithPhasesAndOverlap(buildPhaseMeasurements, null).nativeElement as HTMLElement;
    expect(el.querySelector('gr-tab-switch')).toBeNull();
    expect(el.querySelector('.summary')).toBeNull();
  });

  it('names the reason instead of offering At dispatch after a flat core check', () => {
    const el = createFixtureWithPhasesAndOverlap(buildPhaseMeasurements, { kind: 'flat_core_check', reason: 'no_worker_metrics' }).nativeElement as HTMLElement;
    expect(el.querySelector('gr-tab-switch')).toBeNull();
    expect(el.querySelector('.summary')?.textContent).toContain('flat core check: no worker metrics');
  });

  it('draws the worker limits, the other build and the peak summary at dispatch', async () => {
    const fixture = createFixtureWithPhasesAndOverlap(buildPhaseMeasurements, phaseOverlapWithRunningGcc);
    const el = fixture.nativeElement as HTMLElement;
    const tabs = Array.from(el.querySelectorAll<HTMLButtonElement>('gr-tab-switch [role=tab]'));
    expect(tabs.map((t) => t.textContent?.trim())).toEqual(['Measured', 'At dispatch']);

    tabs[1].click();
    fixture.detectChanges();
    await fixture.whenStable();

    expect(el.querySelector('.summary')?.textContent?.trim()).toBe('peak 6/8 cores, 12/16 GB, 2 parallel builds');
    const series = echarts.getInstanceByDom(el.querySelector('.chart') as HTMLElement)?.getOption()['series'] as { name: string; data: number[][] }[];
    expect(series.find((s) => s.name === 'Worker cores')?.data).toEqual([[0, 8], [600_000, 8]]);
    expect(series.find((s) => s.name === 'Worker RAM')?.data).toEqual([[0, 16], [600_000, 16]]);
    expect(series.map((s) => s.name)).toContain('gcc');
  });

  it('shows only the dispatch view when the build reported no phases yet', () => {
    const el = createFixtureWithPhasesAndOverlap([], phaseOverlapWithRunningGcc).nativeElement as HTMLElement;
    expect(el.querySelector('gr-tab-switch')).toBeNull();
    expect(el.querySelector('.summary')?.textContent).toContain('2 parallel builds');
  });
});
