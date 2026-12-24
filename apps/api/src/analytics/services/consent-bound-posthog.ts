/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { AsyncLocalStorage } from 'node:async_hooks'
import { PostHog } from 'posthog-node'
import { logSignupAttribution, signupAttributionEvent } from '../signup-attribution-log'

type DeliveryAttempt = { signup: boolean; status?: number; failed: boolean }

export class ConsentBoundPostHog extends PostHog {
  private readonly delivery = new AsyncLocalStorage<DeliveryAttempt>()

  constructor(...args: ConstructorParameters<typeof PostHog>) {
    super(...args)
    // Capture v1 reports per-event failures through 'error' even when HTTP returns 2xx.
    this.on('error', () => {
      const attempt = this.delivery.getStore()
      if (attempt) attempt.failed = true
    })
  }

  /** Resolves to whether PostHog accepted the event. */
  async deliver(event: Parameters<PostHog['captureImmediate']>[0]): Promise<boolean> {
    const attempt: DeliveryAttempt = { signup: event.event === signupAttributionEvent, failed: false }
    await this.delivery.run(attempt, () => this.captureImmediate(event))
    const { signup, status, failed } = attempt
    if (failed || status === undefined || status < 200 || status >= 300) return false
    if (signup) logSignupAttribution({ outcome: 'delivered', http_status: status })
    return true
  }

  override async fetch(...args: Parameters<PostHog['fetch']>): ReturnType<PostHog['fetch']> {
    const attempt = this.delivery.getStore()
    if (!attempt) return super.fetch(...args)
    if (attempt.signup) logSignupAttribution({ outcome: 'sending' })
    const response = await super.fetch(...args)
    attempt.status = response.status
    return response
  }
}
