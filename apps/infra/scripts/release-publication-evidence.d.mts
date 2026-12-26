// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

export function readJobs(
  repo: string,
  run: string,
  attempt: string,
): Promise<Array<{ name: string; status: string; conclusion: string | null }>>
