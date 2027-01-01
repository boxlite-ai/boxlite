/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { v5 } from 'uuid'

/** Keep the namespace stable across devices, organizations and deployments of this experiment. */
export function quickstartUseCasesGroup(subject?: string) {
  if (!subject || import.meta.env.VITE_QUICKSTART_USE_CASES !== 'true') return
  const bucket = v5(`quickstart-use-cases:v1:${subject}`, v5.URL)
  return bucket[0] < '8' ? 'control' : 'link'
}
