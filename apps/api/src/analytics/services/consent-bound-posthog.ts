/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { AsyncLocalStorage } from 'node:async_hooks'
import { PostHog } from 'posthog-node'
import { logSignupAttribution, signupAttributionEvent } from '../signup-attribution-log'

type SignupAttempt = { status?: number; failed: boolean }

export class ConsentBoundPostHog extends PostHog {
  private readonly signupDelivery = new AsyncLocalStorage<SignupAttempt>()

  constructor(...args: ConstructorParameters<typeof PostHog>) {
    super(...args)
    // Capture v1 reports per-event failures through 'error' even when HTTP returns 2xx.
    this.on('error', () => {
      const attempt = this.signupDelivery.getStore()
      if (attempt) attempt.failed = true
    })
  }

  async deliver(event: Parameters<PostHog['captureImmediate']>[0]): Promise<void> {
    if (event.event !== signupAttributionEvent) return this.captureImmediate(event)

    const attempt: SignupAttempt = { failed: false }
    await this.signupDelivery.run(attempt, () => this.captureImmediate(event))
    const { status, failed } = attempt
    if (!failed && status !== undefined && status >= 200 && status < 300) {
      logSignupAttribution({ outcome: 'delivered', http_status: status })
    }
  }

  override async fetch(...args: Parameters<PostHog['fetch']>): ReturnType<PostHog['fetch']> {
    const attempt = this.signupDelivery.getStore()
    if (!attempt) return super.fetch(...args)
    logSignupAttribution({ outcome: 'sending' })
    const response = await super.fetch(...args)
    attempt.status = response.status
    return response
  }
}
