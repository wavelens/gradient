/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { HttpResponse } from '@angular/common/http';
import { Injectable, inject } from '@angular/core';
import { EMPTY, Observable, expand, map, reduce } from 'rxjs';
import type {
  AnswerGroup,
  AnswersRequest,
  ChangeCustomLicenseRequest,
  ChangeLockFileParserRequest,
  CreateFilePatternRequest,
  CreateLockFileParserRequest,
  CustomLicenseCreateRequest,
  CustomerPage,
  DeletedResponse,
  EntryPointSummary,
  EvaluationSummary,
  FilePatternUpdateRequest,
  LicenseLookupAnswer,
  LockFileParser,
  LockFilePreview,
  LockFilePreviewRequest,
  ManufacturerRequest,
  ManufacturerResponse,
  PaginatedEntryPoints,
  ProductReleasesResponse,
  ProductRequest,
  ProductResponse,
  ProjectFilePattern,
  ProjectLicense,
  ProjectLockFileParser,
  ProjectProduct,
  PublishSbomRequest,
  PublishSbomsRequest,
  PublishedSbom,
  PublishedSbomChanges,
  PublishedSbomVersion,
  ReadableFileNamesReply,
  ReleasePatchRequest,
  ReleaseRequest,
  ReleaseSbomResponse,
  ReleaseSbomResult,
  ReleaseSummary,
  SaveAnswersResponse,
  SbomComparisonReply,
  SbomPreview,
  SbomFileFormat,
  SbomPackageDetails,
  SupplierSbomUploadForm,
  TagBuildsResponse,
  TaskProductsResponse,
  TextLockReadSettings,
  UndoAnswersRequest,
} from '@core/models';
import { asSectionRequest } from '@core/interceptors/request-context';
import { apiPath, appendQueryParams } from './api-path';
import { ApiService } from './api.service';

const evaluationsPerRequest = 100;
const packagesPerRequest = 100;

@Injectable({ providedIn: 'root' })
export class SbomApiService {
  private api = inject(ApiService);

  listProjectProducts(project: string): Observable<ProjectProduct[]> {
    return this.api.get<ProjectProduct[]>(apiPath`projects/${project}/products`, asSectionRequest());
  }

  getTaskProducts(project: string, task: string): Observable<TaskProductsResponse> {
    return this.api.get<TaskProductsResponse>(apiPath`tasks/${project}/${task}/products`, asSectionRequest());
  }

  getOlderReleases(product: string, before: string): Observable<ProductReleasesResponse> {
    return this.api.get<ProductReleasesResponse>(appendQueryParams(apiPath`products/${product}/releases`, { before }), asSectionRequest());
  }

  getChangedReleases(product: string): Observable<ReleaseSummary[]> {
    return this.api.get<ReleaseSummary[]>(apiPath`products/${product}/changed-releases`, asSectionRequest());
  }

  getTagBuilds(project: string, task: string, patterns: readonly string[]): Observable<TagBuildsResponse> {
    return this.api.get<TagBuildsResponse>(appendQueryParams(apiPath`tasks/${project}/${task}/tag-builds`, { pattern: patterns }), asSectionRequest());
  }

  listFinishedReleaseReadyEvaluations(project: string, task: string): Observable<EvaluationSummary[]> {
    const path = appendQueryParams(apiPath`tasks/${project}/${task}/evaluations`, { release_ready: true, limit: evaluationsPerRequest });
    return this.api.get<EvaluationSummary[]>(path, asSectionRequest()).pipe(
      map((evaluations) => evaluations.filter(({ status }) => status === 'Completed' || status === 'Failed')),
    );
  }

  loadAllEntryPoints(project: string, task: string, evaluation: string): Observable<EntryPointSummary[]> {
    const page = (offset: number) => this.api
      .get<PaginatedEntryPoints>(appendQueryParams(apiPath`tasks/${project}/${task}/entry-points`, { evaluation_id: evaluation, limit: packagesPerRequest, offset }), asSectionRequest())
      .pipe(map((answer) => ({ answer, end: offset + answer.entry_points.length })));
    return page(0).pipe(
      expand(({ answer, end }) => (answer.entry_points.length && end < answer.total ? page(end) : EMPTY)),
      reduce((all, { answer }) => [...all, ...answer.entry_points], [] as EntryPointSummary[]),
    );
  }

  updateProduct(project: string, task: string, product: string, changes: ProductRequest): Observable<ProductResponse> {
    return this.api.patch<ProductResponse>(apiPath`tasks/${project}/${task}/products/${product}`, changes);
  }

  deleteProduct(project: string, task: string, product: string): Observable<DeletedResponse> {
    return this.api.delete<DeletedResponse>(apiPath`tasks/${project}/${task}/products/${product}`);
  }

  collectProduct(product: string): Observable<ProductResponse> {
    return this.api.post<ProductResponse>(apiPath`products/${product}/collect`);
  }

  publishUpdates(product: string, request: PublishSbomsRequest): Observable<ReleaseSbomResult[]> {
    return this.api.post<ReleaseSbomResult[]>(apiPath`products/${product}/published-updates`, request);
  }

  createRelease(project: string, task: string, release: ReleaseRequest): Observable<ReleaseSummary> {
    return this.api.post<ReleaseSummary>(apiPath`tasks/${project}/${task}/releases`, release);
  }

  getEvaluationReleases(evaluation: string): Observable<ReleaseSummary[]> {
    return this.api.get<ReleaseSummary[]>(apiPath`evals/${evaluation}/releases`, asSectionRequest());
  }

  getBuildReleases(build: string): Observable<ReleaseSummary[]> {
    return this.api.get<ReleaseSummary[]>(apiPath`builds/${build}/releases`, asSectionRequest());
  }

  getRelease(release: string): Observable<ReleaseSummary> {
    return this.api.get<ReleaseSummary>(apiPath`releases/${release}`, asSectionRequest());
  }

  updateRelease(release: string, changes: ReleasePatchRequest): Observable<ReleaseSummary> {
    return this.api.patch<ReleaseSummary>(apiPath`releases/${release}`, changes);
  }

  deleteRelease(release: string): Observable<DeletedResponse> {
    return this.api.delete<DeletedResponse>(apiPath`releases/${release}`);
  }

  setUnlistedReason(release: string, reason: string | null): Observable<ReleaseSummary> {
    return this.api.put<ReleaseSummary>(apiPath`releases/${release}/unlisted-reason`, { reason });
  }

  collectRelease(release: string): Observable<ReleaseSummary> {
    return this.api.post<ReleaseSummary>(apiPath`releases/${release}/collect`);
  }

  getReleaseSbom(release: string): Observable<ReleaseSbomResponse> {
    return this.api.get<ReleaseSbomResponse>(apiPath`releases/${release}/sbom`, asSectionRequest());
  }

  getSbomDiff(release: string): Observable<SbomComparisonReply> {
    return this.api.get<SbomComparisonReply>(apiPath`releases/${release}/sbom/changes`, asSectionRequest());
  }

  getReleasePackage(release: string, id: string): Observable<SbomPackageDetails> {
    return this.api.get<SbomPackageDetails>(appendQueryParams(apiPath`releases/${release}/packages`, { id }), asSectionRequest());
  }

  saveAnswers(release: string, answers: AnswersRequest): Observable<SaveAnswersResponse> {
    return this.api.post<SaveAnswersResponse>(apiPath`releases/${release}/answers`, answers);
  }

  undoAnswers(release: string, answerGroup: string, seen: UndoAnswersRequest): Observable<SaveAnswersResponse> {
    return this.api.post<SaveAnswersResponse>(apiPath`releases/${release}/answers/${answerGroup}/undo`, seen);
  }

  listAnswerGroupsBefore(release: string, before?: string): Observable<AnswerGroup[]> {
    return this.api.get<AnswerGroup[]>(appendQueryParams(apiPath`releases/${release}/answers`, { before }), asSectionRequest());
  }

  downloadReleaseSbomDraft(release: string, format: SbomFileFormat): Observable<HttpResponse<Blob>> {
    return this.api.getBlob(apiPath`releases/${release}/sbom/${format}`);
  }

  publishReleaseSbom(release: string, request: PublishSbomRequest): Observable<PublishedSbom> {
    return this.api.post<PublishedSbom>(apiPath`releases/${release}/published`, request);
  }

  listPublishedSbomVersions(release: string): Observable<PublishedSbom[]> {
    return this.api.get<PublishedSbom[]>(apiPath`releases/${release}/published`, asSectionRequest());
  }

  listProductPublishedSboms(product: string): Observable<PublishedSbomVersion[]> {
    return this.api.get<PublishedSbomVersion[]>(apiPath`products/${product}/published-sboms`, asSectionRequest());
  }

  getPublishedSbomChanges(release: string, documentVersion: number, comparedSbom: string): Observable<PublishedSbomChanges> {
    const path = apiPath`releases/${release}/published/${documentVersion}/changes`;
    return this.api.get<PublishedSbomChanges>(appendQueryParams(path, { compare_to_sbom_id: comparedSbom }), asSectionRequest());
  }

  downloadSbomFile(release: string, documentVersion: number, format: SbomFileFormat): Observable<HttpResponse<Blob>> {
    return this.api.getBlob(apiPath`releases/${release}/published/${documentVersion}/${format}`);
  }

  reattachFilesToRelease(release: string, documentVersion: number): Observable<PublishedSbom> {
    return this.api.post<PublishedSbom>(apiPath`releases/${release}/published/${documentVersion}/attachment`);
  }

  uploadContents(release: string, upload: SupplierSbomUploadForm): Observable<SaveAnswersResponse> {
    return this.api.post<SaveAnswersResponse>(apiPath`releases/${release}/uploaded-contents`, toFormData({ ...upload }));
  }

  previewSbomFile(release: string, file: File): Observable<SbomPreview> {
    return this.api.post<SbomPreview>(apiPath`releases/${release}/uploaded-contents/preview`, toFormData({ file }));
  }

  lookUpLicenses(release: string, packages: readonly string[]): Observable<LicenseLookupAnswer[]> {
    return this.api.post<LicenseLookupAnswer[]>(apiPath`releases/${release}/license-lookup`, { packages });
  }

  previewLockFile(release: string, request: LockFilePreviewRequest): Observable<LockFilePreview> {
    return this.api.post<LockFilePreview>(apiPath`releases/${release}/lock-file-preview`, request);
  }

  previewSampleLockFile(project: string, file: File, settings?: TextLockReadSettings, program?: File): Observable<LockFilePreview> {
    const form = toFormData({ file, settings: settings && JSON.stringify(settings), program });
    return this.api.post<LockFilePreview>(apiPath`projects/${project}/lock-file-preview`, form);
  }

  getLockFileParsers(project: string): Observable<LockFileParser[]> {
    return this.api.get<LockFileParser[]>(apiPath`projects/${project}/lock-file-parsers`, asSectionRequest());
  }

  createLockFileParser(project: string, parser: CreateLockFileParserRequest): Observable<ProjectLockFileParser> {
    return this.api.post<ProjectLockFileParser>(apiPath`projects/${project}/lock-file-parsers`, parser);
  }

  updateLockFileParser(project: string, parser: string, changes: ChangeLockFileParserRequest): Observable<ProjectLockFileParser> {
    return this.api.patch<ProjectLockFileParser>(apiPath`projects/${project}/lock-file-parsers/${parser}`, changes);
  }

  deleteLockFileParser(project: string, parser: string): Observable<DeletedResponse> {
    return this.api.delete<DeletedResponse>(apiPath`projects/${project}/lock-file-parsers/${parser}`);
  }

  checkLockFileParser(project: string, wasm: string): Observable<ReadableFileNamesReply> {
    return this.api.post<ReadableFileNamesReply>(apiPath`projects/${project}/lock-file-parsers/check`, { wasm });
  }

  getProjectFilePatterns(project: string): Observable<ProjectFilePattern[]> {
    return this.api.get<ProjectFilePattern[]>(apiPath`projects/${project}/file-patterns`, asSectionRequest());
  }

  createFilePattern(project: string, pattern: CreateFilePatternRequest): Observable<ProjectFilePattern> {
    return this.api.post<ProjectFilePattern>(apiPath`projects/${project}/file-patterns`, pattern);
  }

  updateFilePattern(project: string, pattern: string, changes: FilePatternUpdateRequest): Observable<ProjectFilePattern> {
    return this.api.patch<ProjectFilePattern>(apiPath`projects/${project}/file-patterns/${pattern}`, changes);
  }

  deleteFilePattern(project: string, pattern: string): Observable<DeletedResponse> {
    return this.api.delete<DeletedResponse>(apiPath`projects/${project}/file-patterns/${pattern}`);
  }

  getCustomLicenses(project: string): Observable<ProjectLicense[]> {
    return this.api.get<ProjectLicense[]>(apiPath`projects/${project}/custom-licenses`, asSectionRequest());
  }

  createCustomLicense(project: string, license: CustomLicenseCreateRequest): Observable<ProjectLicense> {
    return this.api.post<ProjectLicense>(apiPath`projects/${project}/custom-licenses`, license);
  }

  updateCustomLicense(project: string, license: string, changes: ChangeCustomLicenseRequest): Observable<ProjectLicense> {
    return this.api.patch<ProjectLicense>(apiPath`projects/${project}/custom-licenses/${license}`, changes);
  }

  deleteCustomLicense(project: string, license: string): Observable<DeletedResponse> {
    return this.api.delete<DeletedResponse>(apiPath`projects/${project}/custom-licenses/${license}`);
  }

  getCustomerPage(product: string, before?: string): Observable<CustomerPage> {
    return this.api.get<CustomerPage>(appendQueryParams(apiPath`published-sboms/${product}`, { before }), asSectionRequest());
  }

  getManufacturer(project: string): Observable<ManufacturerResponse> {
    return this.api.get<ManufacturerResponse>(apiPath`projects/${project}/manufacturer`, asSectionRequest());
  }

  saveManufacturer(project: string, manufacturer: ManufacturerRequest): Observable<ManufacturerResponse> {
    return this.api.put<ManufacturerResponse>(apiPath`projects/${project}/manufacturer`, manufacturer);
  }
}

function toFormData(fields: Record<string, string | File | null | undefined>): FormData {
  const form = new FormData();
  for (const [name, value] of Object.entries(fields)) {
    if (value !== null && value !== undefined) form.append(name, value);
  }
  return form;
}
