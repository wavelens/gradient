/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { LockFileParser, SupplierSbomForm } from './api.generated';

export interface AnswerPackage {
  name: string;
  version: string;
  ecosystem?: string | null;
  license?: string | null;
  author?: string | null;
  source?: string | null;
  purl?: string | null;
  cpe?: string | null;
  dependencies?: string[];
}

export interface ProjectLockFileParser extends LockFileParser {
  id: string;
}

export function isProjectLockFileParser(parser: LockFileParser): parser is ProjectLockFileParser {
  return !parser.built_in && !!parser.id;
}

export interface ReadableFileNamesReply {
  file_names: string[];
}

export type SupplierSbomUploadForm = Omit<SupplierSbomForm, 'file'> & { file: File };

export type SbomFileFormat = 'cyclonedx' | 'spdx';
