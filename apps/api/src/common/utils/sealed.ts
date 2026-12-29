// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ServiceUnavailableException } from '@nestjs/common'
import { createCipheriv, createDecipheriv, createHash, randomBytes } from 'node:crypto'

/** Reads a 32-byte key from the base64 text of the setting called `name`. */
export function sealingKey(value: string | undefined, name: string): Buffer {
  const key = Buffer.from(value ?? '', 'base64')
  if (key.length !== 32 || key.toString('base64') !== value)
    throw new ServiceUnavailableException(`${name} must be a base64-encoded 32-byte key`)
  return key
}

/** Encrypts with AES-256-GCM. Only the same `binding` opens the result, so a copied value is useless elsewhere. */
export function seal(key: Buffer, value: string, binding: string): string {
  const nonce = randomBytes(12)
  const cipher = createCipheriv('aes-256-gcm', key, nonce)
  cipher.setAAD(Buffer.from(binding))
  const ciphertext = Buffer.concat([cipher.update(value, 'utf8'), cipher.final()])
  return Buffer.concat([nonce, cipher.getAuthTag(), ciphertext]).toString('base64')
}

/** Throws when the key, the binding or the text is not the one that was sealed. */
export function unseal(key: Buffer, value: string, binding: string): string {
  const bytes = Buffer.from(value, 'base64')
  const decipher = createDecipheriv('aes-256-gcm', key, bytes.subarray(0, 12))
  decipher.setAAD(Buffer.from(binding))
  decipher.setAuthTag(bytes.subarray(12, 28))
  return Buffer.concat([decipher.update(bytes.subarray(28)), decipher.final()]).toString('utf8')
}

/**
 * A comma-separated list of keys, so that one can be replaced: the first seals, and every one opens what it sealed.
 * Each sealed text starts with the ID of its key, as in `1f0c9a3e.<base64>`.
 */
export class SealingKeys {
  private readonly keys: Map<string, Buffer>
  /** What the ID of the first key makes every new text start with. */
  readonly prefix: string

  constructor(value: string | undefined, name: string) {
    const keys = (value ?? '').split(',').map((item) => sealingKey(item.trim(), name))
    this.keys = new Map(keys.map((key) => [createHash('sha256').update(key).digest('hex').slice(0, 8), key]))
    this.prefix = `${[...this.keys.keys()][0]}.`
  }

  seal(value: string, binding: string): string {
    return this.prefix + seal(this.first(), value, binding)
  }

  /** Throws when its key is not in the list, or the binding or the text is not the one that was sealed. */
  unseal(value: string, binding: string): string {
    const [id, text] = value.split('.')
    const key = this.keys.get(id)
    if (!key || !text) throw new Error('Sealed with a key that is not in the list')
    return unseal(key, text, binding)
  }

  private first(): Buffer {
    return this.keys.values().next().value as Buffer
  }
}
