/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

/** Mirrors Secret::env_key, including collisions such as "chat-prod" and "chat_prod". */
export function secretVariable(name: string) {
  return 'BOXLITE_SECRET_' + (name.replaceAll(/[^a-zA-Z0-9_]/gu, '_').toUpperCase() || '_UNNAMED')
}
