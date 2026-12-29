/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { z } from 'zod'

export const boxSecretBindings = z.array(
  z.object({ name: z.string(), hosts: z.array(z.string()), headerNames: z.array(z.string()) }),
)

export type BoxSecretBinding = z.infer<typeof boxSecretBindings>[number]

interface SecretPolicy {
  name: string
  hosts: string[]
  headers: Record<string, string>
}

export interface SecretSpec extends SecretPolicy {
  value: string
  placeholder?: string
}

export interface SecretMetadata extends SecretPolicy {
  id: string
  placeholder: string
}

export interface SecretPage {
  secrets: SecretMetadata[]
  next_page_token?: string
}
