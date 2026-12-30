/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

/** Credit consumed for settled usage in [from, to), in integer cents by source. */
export type UsageFundingBucket<Time = Date> = {
  from: Time
  to: Time
  creditFromSubscription: number
  creditFromGrant: number
  creditFromPurchase: number
}

export type SeriesGranularity = 'day' | 'hour'
