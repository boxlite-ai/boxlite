/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { RedisOptions } from 'ioredis'

/**
 * Overrides that both socket.io publishers (`@socket.io/redis-adapter` in the
 * gateway and `@socket.io/redis-emitter`) apply to their business-client
 * duplicates.
 *
 * Both publish fire-and-forget — the adapter and emitter never await or catch
 * the publish promise, so a rejected publish is an unhandled rejection and
 * fatal on Node >= 15. `maxRetriesPerRequest: null` keeps outage-issued
 * publishes queued across failovers instead of flushed at the retry limit.
 *
 * `enableAutoPipelining: false` is load-bearing: the business client enables
 * auto-pipelining and `duplicate()` inherits it, but a pipelined batch that
 * loses the connection after a partial reply rejects its remaining commands
 * with `AbortError` immediately — a path `maxRetriesPerRequest: null` does
 * not cover. Publishes are low-volume; one socket write per publish costs
 * nothing. See socket-io-redis-options.spec.ts.
 */
export const SOCKET_IO_REDIS_CLIENT_OPTIONS: Partial<RedisOptions> = {
  maxRetriesPerRequest: null,
  commandTimeout: undefined,
  enableAutoPipelining: false,
}
