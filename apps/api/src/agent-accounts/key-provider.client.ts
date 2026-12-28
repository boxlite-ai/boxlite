// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { BadRequestException, ConflictException, HttpException, ServiceUnavailableException } from '@nestjs/common'
import type { IncomingMessage } from 'node:http'
import { type Fields, fill, type KeyCredential, type KeyProvider } from './key-providers'
import { CredentialRefused } from './openai.client'
import { sendToProvider } from './provider-request'

const MAX_LIST = 16 * 1024 * 1024

/** What the person entered besides the key, once it is what this provider needs. */
export function checkedFields(provider: KeyProvider, entered?: Fields | null): Fields | undefined {
  const rules = provider.fields ?? {}
  if (Object.keys(entered ?? {}).some((name) => !Object.hasOwn(rules, name)))
    throw new BadRequestException('This account does not take one of these fields.')
  const fields: Fields = {}
  for (const [name, { label, rule, optional }] of Object.entries(rules)) {
    const raw = entered?.[name] ?? ''
    // Before the patterns, whose time grows with the square of the length.
    if (typeof raw !== 'string' || raw.length > 2000) throw new BadRequestException(`${label} is not valid.`)
    const value = raw.trim().replace(/\/+$/, '')
    if (value ? !rule.test(value) : !optional)
      throw new BadRequestException(value ? `${label} is not valid.` : `Enter ${label.toLowerCase()}.`)
    if (value) fields[name] = value
  }
  if (provider.unlisted && !provider.named?.(fields).length) throw new BadRequestException(provider.unlisted)
  return provider.fields && fields
}

/** The models that a key can use, in the provider's own order. Throws {@link CredentialRefused} when the provider does not accept the key. */
export async function keyModels(provider: KeyProvider, credential: KeyCredential): Promise<string[]> {
  // First, because a provider may refuse the list for a wrong key in a way that does not say so.
  await prove(provider, credential)
  const named = provider.named?.(credential.fields ?? {}) ?? []
  return named.length ? named : list(provider, credential)
}

async function list(provider: KeyProvider, credential: KeyCredential): Promise<string[]> {
  const pages = await Promise.all(
    [provider.models].flat().map(async (address) => {
      const answer = await ask(provider, credential, address)
      const body = answer.statusCode === 200 ? await json(answer) : answer.destroy()
      const models = provider.entries ? provider.entries(Object(body)) : Object(body).data
      if (Array.isArray(models)) return models
      throw new ServiceUnavailableException(
        `${provider.name} did not list its models. ${provider.named ? 'Enter their names.' : 'Try again.'}`,
      )
    }),
  )
  const usable = pages.flat().filter((model) => typeof model?.id === 'string' && (provider.usable?.(model) ?? true))
  return [...new Set(usable.map((model): string => model.id))]
}

/** Reading the list proves the key already, unless the list is public. */
async function prove(provider: KeyProvider, credential: KeyCredential): Promise<void> {
  const { check, name } = provider
  if (!check) return
  const answer = await ask(provider, credential, check.url, check.post)
  answer.destroy()
  const status = answer.statusCode ?? 0
  // The empty request was refused for its content, so the key itself was accepted.
  if (status === 200 || (check.post && (status === 400 || status === 422))) return
  throw new ServiceUnavailableException(
    `${name} could not check this key. ${provider.fields ? 'Check what you entered, or try again.' : 'Try again.'}`,
  )
}

async function ask(provider: KeyProvider, credential: KeyCredential, address: string, post = false) {
  const request = {
    url: fill(address, credential.fields),
    method: post ? 'POST' : 'GET',
    body: post ? [Buffer.from('{}')] : [],
  }
  const answer = await sendToProvider({
    ...request,
    headers: { ...provider.sign(credential, request), ...(post && { 'content-type': 'application/json' }) },
    signal: AbortSignal.timeout(15_000),
    guarded: !!provider.fields && (!address.startsWith('{ollama}') || !!credential.fields?.address),
  }).catch((error) => {
    // The person entered something that cannot be used.
    if (error instanceof HttpException && error.getStatus() === 400) throw error
    throw new ServiceUnavailableException(`${provider.name} could not be reached. Try again.`)
  })
  const status = answer.statusCode ?? 0
  const refused = (address === provider.check?.url && provider.check.refused) || [401]
  if (!refused.includes(status) && status !== 403) return answer
  answer.destroy()
  if (status !== 403) throw new CredentialRefused(`${provider.name} refused the key`)
  throw new ConflictException(provider.forbidden ?? `${provider.name} does not let this key be used here.`)
}

async function json(answer: IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = []
  let size = 0
  try {
    for await (const chunk of answer) {
      size += chunk.length
      if (size > MAX_LIST) return undefined
      chunks.push(chunk)
    }
    return JSON.parse(Buffer.concat(chunks).toString())
  } catch {
    return undefined
  }
}
