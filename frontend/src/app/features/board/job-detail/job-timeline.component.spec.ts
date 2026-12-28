/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { JobTimelineComponent, depths, phaseLabel, phaseLabelColumnWidth, phaseRows, phaseTooltipHtml } from './job-timeline.component';
import { JobPhaseView } from '@core/models';

function span(seq: number, parent_seq: number | null, phase: string, start_ms: number, end_ms: number): JobPhaseView {
  return { seq, parent_seq, phase, start_ms, end_ms, paths: 0, bytes: 0 };
}

describe('job timeline', () => {
  const NESTED: JobPhaseView[] = [
    { seq: 0, parent_seq: null, phase: 'compress', start_ms: 0, end_ms: 1000, paths: 3, bytes: 0 },
    { seq: 1, parent_seq: 0, phase: 'nar_push', start_ms: 100, end_ms: 900, paths: 3, bytes: 4194304 },
  ];

  it('nests a child phase one level below its parent', () => {
    expect(depths(NESTED)).toEqual([0, 1]);
  });

  it('reports each phase as a share of the job total', () => {
    const rows = phaseRows(NESTED);
    expect(rows[0].durationMs).toBe(1000);
    expect(rows[0].share).toBeCloseTo(1);
    expect(rows[1].durationMs).toBe(800);
    expect(rows[1].share).toBeCloseTo(0.8);
  });

  it('shows the program span of an exec job as the program run on the whole axis', () => {
    const rows = phaseRows([...NESTED, span(2, null, 'program', 1000, 4000)]);
    expect(rows.at(-1)).toEqual(expect.objectContaining({ phase: 'program', startMs: 1000, durationMs: 3000, share: 0.75 }));
    expect(rows[0].share).toBeCloseTo(0.25);
    expect(phaseLabel('program')).toBe('Program run');
  });

  it('shows a phase name with markup as text in the tooltip', () => {
    const [row] = phaseRows([span(0, null, '<img src=x onerror=alert(1)>', 0, 10)]);
    expect(phaseTooltipHtml(row)).toContain('&lt;img src=x onerror=alert(1)&gt;');
    expect(phaseTooltipHtml(row)).not.toContain('<img');
  });

  it('survives a job with no phases', () => {
    expect(phaseRows([])).toEqual([]);
    expect(depths([])).toEqual([]);
  });

  // A truncated timeline can reference a parent that never arrived; the row
  // must still render rather than sending the depth walk into a loop.
  it('treats a dangling parent as a root', () => {
    expect(depths([span(0, 42, 'nar_push', 0, 10)])).toEqual([0]);
  });

  it('does not loop on a span that is its own parent', () => {
    expect(depths([span(0, 0, 'build', 0, 10)])).toEqual([0]);
  });

  it('stops walking when two spans name each other as parent', () => {
    expect(depths([span(1, 2, 'compress', 0, 10), span(2, 1, 'nar_push', 0, 5)])).toEqual([1, 1]);
  });

  it('narrows the phase name column on a phone so the bars keep room', () => {
    expect(phaseLabelColumnWidth(360)).toBeLessThan(phaseLabelColumnWidth(1024));
  });

  it('labels every phase the API can send', () => {
    expect(phaseLabel('nar_push')).toBe('NAR push');
    expect(phaseLabel('nar_fetch')).toBe('NAR fetch');
    expect(phaseLabel('nar_import')).toBe('NAR import');
    expect(phaseLabel('last_input_commit_wait')).toBe('Last-input wait');
    expect(phaseLabel('commit_download')).toBe('Commit download');
    expect(phaseLabel('write_source_path')).toBe('Write source path');
    expect(phaseLabel('load_flake_inputs')).toBe('Load flake inputs');
    expect(phaseLabel('nar_compress')).toBe('NAR compress');
    expect(phaseLabel('sending_nar_bytes')).toBe('NAR send');
    expect(phaseLabel('nar_store_wait')).toBe('NAR-store wait');
    expect(phaseLabel('unknown_99')).toBe('unknown_99');
  });
});

describe('JobTimelineComponent', () => {
  function render(jobFinished: boolean): HTMLElement {
    const fixture = TestBed.createComponent(JobTimelineComponent);
    fixture.componentRef.setInput('phases', [span(0, null, 'program', 0, 4000)]);
    fixture.componentRef.setInput('jobFinished', jobFinished);
    fixture.detectChanges();
    return fixture.nativeElement as HTMLElement;
  }

  it('says more phases follow while the job runs and drops the note once it finished', () => {
    expect(render(false).querySelector('.unfinished-note')?.textContent).toContain('after job completion');
    expect(render(true).querySelector('.unfinished-note')).toBeNull();
  });

  it('marks start, paths and size as the columns a phone hides', () => {
    const hidden = Array.from(render(true).querySelectorAll('thead .job-board-table-cell-hidden-on-phone')).map((cell) => cell.textContent?.trim());
    expect(hidden).toEqual(['Start', 'Paths', 'Size']);
  });
});
