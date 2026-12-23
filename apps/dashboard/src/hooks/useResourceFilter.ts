/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { createParser, useQueryState } from 'nuqs'

/** Match a single-line filter, including any length limit enforced by its input. */
export function singleLineFilter(maxLength?: number) {
  return createParser({
    parse: (value) => (/[\r\n]/.test(value) || (maxLength !== undefined && value.length > maxLength) ? null : value),
    serialize: String,
  }).withDefault('')
}

export function useResourceFilter(maxLength?: number) {
  return useQueryState('q', singleLineFilter(maxLength))
}
