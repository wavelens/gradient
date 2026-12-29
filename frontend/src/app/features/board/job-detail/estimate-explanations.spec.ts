/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { InstanceContextView, JobEstimateView, WorkerContextView } from '@core/services/board.service';
import { getEstimateRowExplanations } from './estimate-explanations';

const worker = { cpu_count: 16, ram_total_mb: 32_768, ram_free_mb: 8_192 } as WorkerContextView;
const instance = { peak_ram_mb: { w5m: null, w1h: 2_048, w24h: null } } as InstanceContextView;

function estimate(overrides: Partial<JobEstimateView>): JobEstimateView {
  return {
    own_samples: 0,
    cores: 1,
    ram_mb: 30_000,
    build_ms: 60_000,
    output_nar_bytes: null,
    ...overrides,
  };
}

describe('getEstimateRowExplanations', () => {
  it('names the out-of-memory cap and the own builds behind the prediction', () => {
    const why = getEstimateRowExplanations(
      estimate({ own_samples: 3, core_count_reason: 'capped_for_out_of_memory', ram_need: { predicted: 30_000 } }),
      worker,
      instance,
    );
    expect(why.cores).toContain('ran out of memory');
    expect(why.cores).toContain('1 core on this build');
    expect(why.ram).toBe('Predicted from 3 earlier builds of this derivation, scaled to 1 core.');
  });

  it('shows the worker RAM that forced fewer cores', () => {
    const why = getEstimateRowExplanations(estimate({ core_count_reason: 'fits_free_ram' }), worker, instance);
    expect(why.cores).toContain('free RAM');
    expect(why.cores).toContain('8');
    expect(why.cores).toContain('start now');
  });

  it('says the build waits for free RAM when even one core does not fit', () => {
    const why = getEstimateRowExplanations(estimate({ core_count_reason: 'waits_for_free_ram' }), worker, instance);
    expect(why.cores).toContain('Even with 1 core');
    expect(why.cores).toContain('8');
    expect(why.cores).not.toContain('start now');
  });

  it('says the build waits for a worker with more total RAM', () => {
    const why = getEstimateRowExplanations(
      estimate({ cores: 16, core_count_reason: 'waits_for_larger_worker' }),
      worker,
      instance,
    );
    expect(why.cores).toContain('16 cores');
    expect(why.cores).toContain('32');
    expect(why.cores).toContain('larger worker');
  });

  it('says the build waits for more memory after an out-of-memory kill', () => {
    const cores = (offered: Partial<WorkerContextView>) =>
      getEstimateRowExplanations(
        estimate({ core_count_reason: 'waits_for_more_memory', ram_need: { predicted: 30_720 } }),
        { ...worker, ...offered },
        instance,
      ).cores;
    expect(cores({ ram_without_jobs_mb: 20_480 })).toContain('at least 30.0 GiB. This worker can give at most 20.0 GiB.');
    expect(cores({ ram_total_mb: 10_240 })).toContain('This worker can give at most 8.0 GiB.');
  });

  it('says the idle worker with the most RAM runs the build as a last resort', () => {
    const why = getEstimateRowExplanations(estimate({ core_count_reason: 'runs_on_largest_ram_worker' }), worker, instance);
    expect(why.cores).toContain('with 1 core');
    expect(why.cores).toContain('32');
    expect(why.cores).toContain('last resort');
  });

  it('compares a too high RAM prediction with the largest usable worker', () => {
    const why = getEstimateRowExplanations(estimate({ core_count_reason: 'predicted_ram_too_high' }), worker, instance);
    expect(why.cores).toContain('largest worker that the project can use');
  });

  it('passes through the text of a custom scoring policy', () => {
    const why = getEstimateRowExplanations(
      estimate({ core_count_reason: { custom_policy: 'Licence allows 1 core.' } }),
      worker,
      instance,
    );
    expect(why.cores).toBe('Licence allows 1 core.');
  });

  it('explains the default reservation of unmeasured builds and the prediction of new packages', () => {
    const why = getEstimateRowExplanations(
      estimate({ ram_need: 'unmeasured' }),
      worker,
      instance,
    );
    expect(why.ram).toContain('average peak RAM');
    expect(why.buildTime).toBe('Predicted from builds of packages with a similar name and inputs, scaled to 1 core.');
  });
});
