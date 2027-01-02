/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

import { parseAsInteger, parseAsIsoDateTime, parseAsStringLiteral } from 'nuqs'

export const TAB_VALUES = ['overview', 'logs', 'traces', 'metrics', 'spending'] as const
export type TabValue = (typeof TAB_VALUES)[number]

export const tabParser = parseAsStringLiteral(TAB_VALUES).withDefault('overview')

export const tracesSearchParams = {
  tracesPage: parseAsInteger.withDefault(1),
}

export const timeRangeSearchParams = {
  from: parseAsIsoDateTime,
  to: parseAsIsoDateTime,
}
