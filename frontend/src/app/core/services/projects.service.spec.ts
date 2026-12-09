/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { environment } from '@environments/environment';
import type { ProjectSummary } from '@core/models';
import { ProjectsService } from './projects.service';

const apiUrl = environment.apiUrl;
const projectsNamed = (from: number, count: number) =>
  Array.from({ length: count }, (_, i) => ({ name: `p${from + i}` }) as ProjectSummary);

describe('ProjectsService.getAllProjects', () => {
  let projectsService: ProjectsService;
  let httpMock: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [ProjectsService, provideHttpClient(), provideHttpClientTesting()],
    });
    projectsService = TestBed.inject(ProjectsService);
    httpMock = TestBed.inject(HttpTestingController);
  });

  afterEach(() => httpMock.verify());

  it('requests every page until the total is reached', () => {
    let names: string[] = [];
    projectsService.getAllProjects().subscribe((projects) => (names = projects.map((project) => project.name)));

    httpMock
      .expectOne(`${apiUrl}/projects?page=1&per_page=100`)
      .flush({ error: false, message: { items: projectsNamed(0, 100), total: 130, page: 1, per_page: 100 } });
    httpMock
      .expectOne(`${apiUrl}/projects?page=2&per_page=100`)
      .flush({ error: false, message: { items: projectsNamed(100, 30), total: 130, page: 2, per_page: 100 } });

    expect(names.length).toBe(130);
    expect(names.at(-1)).toBe('p129');
  });
});
