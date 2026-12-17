/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

/**
 * Commands the business client keeps out of ioredis auto-pipelining even
 * though it enables batching.
 *
 * A pipelined batch that loses the connection after a partial reply rejects
 * its remaining commands with `AbortError` — they are dropped, not re-sent.
 * `PUBLISH` must not take that path: the readiness waiters settle on the
 * `BOX_EVENT_CHANNEL` publish, and its failure is only caught and logged, so
 * an aborted publish would silently turn a running Box's create wait into a
 * +2s fresh-read recovery or a 408 at the timeout. A standalone `PUBLISH`
 * rides the reconnect queue and is re-sent when the connection returns.
 * Publishes are low-frequency (state transitions), so losing their batching
 * costs one socket write each. See business-redis-options.spec.ts.
 */
export const BUSINESS_REDIS_AUTOPYPELINING_IGNORED_COMMANDS: string[] = ['publish']
