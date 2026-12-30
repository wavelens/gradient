/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ApiError } from '@core/services/api.service';
import { readFileAsBase64 } from './read-file-as-base64';

export const maxProgramBytes = 10 * 1024 * 1024;
const programStartBytes = [0x00, 0x61, 0x73, 0x6d];
const noServerStatus = 0;

export async function readProgramAsBase64(file: File): Promise<string> {
  if (file.size > maxProgramBytes) throw new ApiError('The program can be at most 10 MiB large.', noServerStatus);
  const readStart = file.slice(0, programStartBytes.length).arrayBuffer();
  const start = new Uint8Array(await readStart.catch(rejectUnreadableFile));
  if (!programStartBytes.every((byte, index) => start[index] === byte)) throw new ApiError('This is not a WebAssembly program.', noServerStatus);
  return readFileAsBase64(file).catch(rejectUnreadableFile);
}

function rejectUnreadableFile(): never {
  throw new ApiError('Failed to read the file. Choose it again.', noServerStatus);
}
