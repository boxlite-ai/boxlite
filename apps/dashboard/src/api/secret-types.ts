/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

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
