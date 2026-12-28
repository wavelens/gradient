/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TestBed } from '@angular/core/testing';
import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { Observable } from 'rxjs';
import { environment } from '@environments/environment';
import { ProjectGitRepositoryService } from './project-git-repository.service';

const listUrl = `${environment.apiUrl}/projects/acme/task-repositories`;
const repository = 'https://github.com/acme/web';

interface ExpectedRequest {
  name: string;
  send: (service: ProjectGitRepositoryService) => Observable<unknown>;
  method: string;
  url: string;
  body: unknown;
}

const requests: ExpectedRequest[] = [
  { name: 'list', send: (service) => service.list('acme'), method: 'GET', url: listUrl, body: null },
  {
    name: 'add',
    send: (service) => service.add('acme', repository, null),
    method: 'POST',
    url: listUrl,
    body: { repository, git_host_connection: null },
  },
  {
    name: 'connection change',
    send: (service) => service.setGitRepoHostConnection('acme', 'r1', 'c1'),
    method: 'PATCH',
    url: `${listUrl}/r1`,
    body: { git_host_connection: 'c1' },
  },
  { name: 'sync', send: (service) => service.syncTasks('acme', 'r1'), method: 'POST', url: `${listUrl}/r1/sync`, body: {} },
  { name: 'removal', send: (service) => service.remove('acme', 'r1'), method: 'DELETE', url: `${listUrl}/r1`, body: null },
];

describe('ProjectGitRepositoryService', () => {
  it.each(requests)('sends the $name request', ({ send, method, url, body }) => {
    TestBed.configureTestingModule({ providers: [provideHttpClient(), provideHttpClientTesting()] });
    const http = TestBed.inject(HttpTestingController);
    const answers: unknown[] = [];
    send(TestBed.inject(ProjectGitRepositoryService)).subscribe((answer) => answers.push(answer));
    const sent = http.expectOne(url);
    expect(sent.request.method).toBe(method);
    expect(sent.request.body).toEqual(body);
    sent.flush({ error: false, message: 'answer' });
    expect(answers).toEqual(['answer']);
    http.verify();
  });
});
