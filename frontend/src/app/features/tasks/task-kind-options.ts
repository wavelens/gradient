/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { TaskKind } from '@core/models';

export const taskKindOptions: { label: string; value: TaskKind }[] = [
  { label: 'Build only', value: 'build_only' },
  { label: 'Build and publish channel', value: 'build_and_publish_channel' },
];
