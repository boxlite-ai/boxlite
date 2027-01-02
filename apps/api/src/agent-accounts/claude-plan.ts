// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { BadRequestException } from '@nestjs/common'
import { z } from 'zod'
import type { KeyProvider } from './key-providers'

export const CLAUDE_PLAN = 'claude-plan'
const target = z
  .strictObject({
    scope: z.enum(['personal', 'organization']),
    label: z
      .string()
      .trim()
      .min(1)
      .max(80)
      .regex(/^[^\p{Cc}]+$/u),
    id: z.uuid().optional(),
    keep_chats: z.boolean().optional(),
  })
  .refine(({ id, keep_chats }) => !keep_chats || id !== undefined)
const printable = z
  .string()
  .min(1)
  .max(4096)
  .regex(/^[\x21-\x7e]+$/)
const completion = z.union([
  target.safeExtend({ token: printable.regex(/^sk-ant-oat\d+-[\w-]+$/) }),
  target.safeExtend({ attempt_id: printable, code: printable }),
])
const attempt = target.safeExtend({ attempt_id: z.uuid(), action: z.enum(['check', 'cancel']) })

export type PlanTarget = z.infer<typeof target>
export const planBinding = ({ scope, label, id, keep_chats = false }: PlanTarget) =>
  JSON.stringify([scope, label, id, keep_chats])

export function planInput(body: unknown) {
  const value = target.safeParse(body)
  if (!value.success) throw new BadRequestException('Select a scope and name your Claude subscription.')
  return value.data
}

export function planCompletion(body: unknown) {
  const value = completion.safeParse(body)
  if (!value.success) throw new BadRequestException('Enter a Claude sign-in code or setup token.')
  return value.data
}

export function planAttempt(body: unknown) {
  const value = attempt.safeParse(body)
  if (!value.success) throw new BadRequestException('Choose a Claude sign-in to check or cancel.')
  return value.data
}

// The upstream account cannot be selected through API key routes or sent to a custom endpoint.
export const claudePlan: KeyProvider = {
  name: 'Claude',
  opencode: '',
  api: { messages: 'https://api.anthropic.com/v1' },
  models: 'https://api.anthropic.com/v1/models?limit=1000',
  usable: ({ id }) => typeof id === 'string' && /^claude-[a-z0-9.-]+$/.test(id),
  sign: ({ key }) => ({ authorization: `Bearer ${key}`, 'anthropic-version': '2023-06-01' }),
}
