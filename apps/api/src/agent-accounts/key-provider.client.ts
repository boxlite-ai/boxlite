// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConflictException, ServiceUnavailableException } from '@nestjs/common'
import type { KeyProvider } from './key-providers'
import { CredentialRefused } from './openai.client'

/** The models that a key can use, in the provider's own order. Throws {@link CredentialRefused} when the provider does not accept the key. */
export async function keyModels(provider: KeyProvider, key: string): Promise<string[]> {
  const [answer] = await Promise.all([ask(provider, key, provider.models), prove(provider, key)])
  const body = await answer.json().catch(() => null)
  if (!answer.ok || !Array.isArray(body?.data))
    throw new ServiceUnavailableException(`${provider.name} did not list its models. Try again.`)
  return body.data
    .filter((model: Record<string, unknown>) => typeof model?.id === 'string' && (provider.usable?.(model) ?? true))
    .map((model: { id: string }) => model.id)
}

/** Reading the list proves the key already, unless the list is public. */
async function prove(provider: KeyProvider, key: string): Promise<void> {
  const { check } = provider
  if (!check) return
  const { ok, status } = await ask(provider, key, check.url, check.post)
  // The empty request was refused for its content, so the key itself was accepted.
  if (ok || (check.post && (status === 400 || status === 422))) return
  throw new ServiceUnavailableException(`${provider.name} could not check this key. Try again.`)
}

async function ask(provider: KeyProvider, key: string, url: string, post = false): Promise<Response> {
  const answer = await fetch(url, {
    ...(post && { method: 'POST', body: '{}' }),
    headers: { ...provider.headers(key), ...(post && { 'content-type': 'application/json' }) },
    redirect: 'error',
    signal: AbortSignal.timeout(15_000),
  }).catch(() => {
    throw new ServiceUnavailableException(`Could not reach ${provider.name}. Try again.`)
  })
  const refused = (url === provider.check?.url && provider.check.refused) || [401]
  if (refused.includes(answer.status)) throw new CredentialRefused(`${provider.name} refused the key`)
  // A policy, a region or a restricted key. The key itself still works.
  if (answer.status === 403)
    throw new ConflictException(provider.check?.forbidden ?? `${provider.name} does not let this key be used here.`)
  return answer
}
