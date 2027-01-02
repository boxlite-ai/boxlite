// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { BadRequestException } from '@nestjs/common'
import { z } from 'zod'
import type { KeyProvider } from './key-providers'

export const CLAUDE_PLAN = 'claude-plan'
const name = {
  scope: z.enum(['personal', 'organization']),
  label: z
    .string()
    .trim()
    .min(1)
    .max(80)
    .regex(/^[^\p{Cc}]+$/u),
  id: z.uuid().optional(),
}
const printable = z
  .string()
  .min(1)
  .max(4096)
  .regex(/^[\x21-\x7e]+$/)
const target = z.strictObject(name)
const completion = z.union([
  z.strictObject({ ...name, token: printable.regex(/^sk-ant-oat\d+-[\w-]+$/) }),
  z.strictObject({ ...name, attempt_id: printable, code: printable }),
])

export type PlanTarget = z.infer<typeof target>
export const planBinding = ({ scope, label, id }: PlanTarget) => JSON.stringify([scope, label, id])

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

// The upstream account cannot be selected through API key routes or sent to a custom endpoint.
export const claudePlan: KeyProvider = {
  name: 'Claude',
  opencode: '',
  api: { messages: 'https://api.anthropic.com/v1' },
  models: 'https://api.anthropic.com/v1/models?limit=1000',
  usable: ({ id }) => typeof id === 'string' && /^claude-[a-z0-9.-]+$/.test(id),
  sign: ({ key }) => ({ authorization: `Bearer ${key}`, 'anthropic-version': '2023-06-01' }),
}
