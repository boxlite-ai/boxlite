/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import {
  ConflictException,
  HttpException,
  NotFoundException,
  OnModuleInit,
  ServiceUnavailableException,
} from '@nestjs/common'
import { DataSource, QueryRunner } from 'typeorm'
import { CredentialEnvelope, CredentialIdentity, ProxyCredentialCipher } from './proxy-credential-cipher'
import {
  ProxyCredential,
  ProxyPatch,
  registrationId,
  validateProxyCredential,
  validateReplacement,
} from './proxy-registration.input'

type Registration = CredentialIdentity & { name: string; envelope: CredentialEnvelope | null }
type PublicProxy = {
  registration_id: string
  name: string
  url: string
  credential_configured: boolean
}
const publicColumns = 'id AS registration_id, name, url, envelope IS NOT NULL AS credential_configured'
const notFound = () => new NotFoundException('Proxy registration not found')
const unavailable = () => new ServiceUnavailableException('Proxy registry unavailable')
const conflict = () => new ConflictException('Proxy registration has an active reference or conflicting update')
const asPublic = ({ id, name, url, envelope }: Registration): PublicProxy => ({
  registration_id: id,
  name,
  url,
  credential_configured: envelope !== null,
})

export class ProxyRegistryStore implements OnModuleInit {
  constructor(
    private readonly source: DataSource,
    private readonly cipher: ProxyCredentialCipher,
  ) {}

  async onModuleInit(): Promise<void> {
    if (!this.cipher.keyIds.length) return
    await this.transaction(async (tx) => {
      const { empty, candidate } = await this.lockKeyRing(tx)
      // A suspended registry must keep its readers without electing a writer.
      if (!empty || !candidate) return
      // A checkpoint can outlive its source Box.
      const [history] = await tx.query(`
        SELECT EXISTS (SELECT 1 FROM outbound_proxy_registration)
            OR EXISTS (SELECT 1 FROM checkpoint WHERE environment ? 'outboundProxy') AS retained
      `)
      if (history?.retained !== false) throw unavailable()
      await this.selectWriter(tx, candidate)
    })
  }

  // Serialize writer changes, including the first insert when there is no row to lock.
  private async lockKeyRing(tx: QueryRunner) {
    await tx.query('LOCK TABLE outbound_proxy_key IN SHARE ROW EXCLUSIVE MODE')
    const keys: { id: string; active: boolean; retired: boolean; required: boolean }[] = await tx.query(`
      SELECT id, active, retired, EXISTS (
        SELECT 1 FROM outbound_proxy_registration WHERE key_id = k.id
      ) AS required FROM outbound_proxy_key k
    `)
    const writer = keys.find((key) => key.active)?.id ?? null
    for (const key of keys) {
      if (key.active || key.required) this.cipher.requireKey(key.id)
    }
    const seen = new Set(keys.map(({ id }) => id))
    const candidates = this.cipher.keyIds.filter((id) => !seen.has(id))
    const empty = keys.length === 0
    if (candidates.length > 1 || (empty && candidates.length !== 1)) throw unavailable()
    const retained = keys.filter((key) => !key.retired)
    const predecessor = writer ?? (retained.length === 1 ? retained[0].id : null)
    return { writer, candidate: candidates[0] ?? null, empty, predecessor }
  }

  async rotation() {
    return this.transaction(async (tx) => {
      const { writer, candidate } = await this.lockKeyRing(tx)
      return { writer, candidate }
    })
  }

  async list(organizationId: string): Promise<PublicProxy[]> {
    return this.transaction((tx) =>
      tx.query(`SELECT ${publicColumns} FROM outbound_proxy_registration WHERE organization_id = $1 ORDER BY name`, [
        organizationId,
      ]),
    )
  }

  async get(organizationId: string, name: string): Promise<PublicProxy> {
    return this.transaction(async (tx) => {
      const [row] = await tx.query(
        `SELECT ${publicColumns} FROM outbound_proxy_registration WHERE organization_id = $1 AND name = $2`,
        [organizationId, name],
      )
      if (!row) throw notFound()
      return row
    })
  }

  async create(
    organizationId: string,
    input: { name: string; url: string; credential?: ProxyCredential | null },
  ): Promise<PublicProxy> {
    const credential = input.credential ?? null
    validateProxyCredential(input.url, credential)
    return this.transaction(async (tx) => {
      const entry: Registration = { organizationId, id: randomUUID(), name: input.name, url: input.url, envelope: null }
      if (credential) entry.envelope = this.cipher.seal(await this.writer(tx), entry, credential)
      await tx.query(
        'INSERT INTO outbound_proxy_registration (organization_id, id, name, url, envelope) VALUES ($1, $2, $3, $4, $5)',
        [organizationId, entry.id, entry.name, entry.url, entry.envelope],
      )
      return asPublic(entry)
    })
  }

  async update(organizationId: string, name: string, patch: ProxyPatch): Promise<PublicProxy | undefined> {
    validateReplacement(patch)
    if (patch.url === undefined && patch.credential === undefined) return
    return this.transaction(async (tx) => {
      const previous = await this.lockRegistration(tx, organizationId, name)
      if (patch.registration_id !== previous.id) throw conflict()
      const url = patch.url ?? previous.url
      let credential = patch.credential ?? null
      if (patch.credential === undefined && previous.envelope) {
        if (url !== previous.url)
          throw new ConflictException('An endpoint change requires an explicit credential choice')
        credential = this.cipher.open(previous.envelope, previous)
      }
      validateProxyCredential(url, credential)
      const current: Registration = { ...previous, url, envelope: null }
      if (credential) current.envelope = this.cipher.seal(await this.writer(tx), current, credential)
      await this.replaceValue(tx, current)
      return asPublic(current)
    })
  }

  private async replaceValue(tx: QueryRunner, current: Registration) {
    await tx.query(
      'UPDATE outbound_proxy_registration SET url = $3, envelope = $4 WHERE organization_id = $1 AND id = $2',
      [current.organizationId, current.id, current.url, current.envelope],
    )
  }

  async remove(organizationId: string, name: string, expectedId: string): Promise<void> {
    registrationId(expectedId)
    await this.transaction(async (tx) => {
      const { id } = await this.lockRegistration(tx, organizationId, name)
      if (id !== expectedId) throw conflict()
      const [pin] = await tx.query(
        `SELECT 1 WHERE EXISTS (
           SELECT 1 FROM checkpoint WHERE "organizationId" = $1
             AND environment #>> '{outboundProxy,registrationId}' = $2
         ) OR EXISTS (
           SELECT 1 FROM job j WHERE j."resourceType"='BOX' AND j.type='OUTBOUND_PROXY' AND j."completedAt" IS NULL
             AND j.payload::jsonb #>> '{intent,key,organization}' = $1::text
             AND $2 IN (j.payload::jsonb->>'pin', j.payload::jsonb->>'previousPin')
         )`,
        [organizationId, id],
      )
      if (pin) throw conflict()
      await tx.query('DELETE FROM outbound_proxy_registration WHERE organization_id = $1 AND id = $2', [
        organizationId,
        id,
      ])
    })
  }

  async activateKey(keyId: string, predecessor: string): Promise<void> {
    this.cipher.requireKey(keyId)
    await this.transaction(async (tx) => {
      const { writer, candidate, predecessor: previous } = await this.lockKeyRing(tx)
      if (writer === keyId) return
      if (!previous || previous !== predecessor || candidate !== keyId) throw conflict()
      await this.selectWriter(tx, keyId)
    })
  }

  private async selectWriter(tx: QueryRunner, keyId: string): Promise<void> {
    await tx.query('UPDATE outbound_proxy_key SET active = false WHERE active')
    await tx.query('INSERT INTO outbound_proxy_key (id, active) VALUES ($1, true)', [keyId])
  }

  async retireKey(keyId: string): Promise<void> {
    await this.transaction(async (tx) => {
      const { writer } = await this.lockKeyRing(tx)
      const [used] = await tx.query('SELECT 1 FROM outbound_proxy_registration WHERE key_id = $1 LIMIT 1', [keyId])
      if (writer === keyId || used) throw conflict()
      await tx.query('UPDATE outbound_proxy_key SET retired = true WHERE id = $1', [keyId])
    })
  }

  async reseal(organizationId: string, name: string): Promise<void> {
    await this.transaction(async (tx) => {
      const current = await this.lockRegistration(tx, organizationId, name)
      if (!current.envelope) return
      const keyId = await this.writer(tx)
      if (current.envelope.keyId === keyId) return
      const credential = this.cipher.open(current.envelope, current)
      current.envelope = this.cipher.seal(keyId, current, credential)
      await this.replaceValue(tx, current)
    })
  }

  private async lockRegistration(tx: QueryRunner, organizationId: string, name: string): Promise<Registration> {
    const [entry] = await tx.query(
      `SELECT organization_id AS "organizationId", id, name, url, envelope
       FROM outbound_proxy_registration WHERE organization_id = $1 AND name = $2 FOR UPDATE`,
      [organizationId, name],
    )
    if (!entry) throw notFound()
    return entry
  }

  // Hold the selected writer through commit so rotation waits for in-flight saves.
  private async writer(tx: QueryRunner): Promise<string> {
    // A lock wait can skip the deactivated row before this statement sees its successor.
    // Read once more with a fresh READ COMMITTED snapshot, before any encryption.
    for (let attempt = 0; attempt < 2; attempt++) {
      const [key] = await tx.query('SELECT id FROM outbound_proxy_key WHERE active FOR SHARE')
      if (key) return key.id
    }
    throw unavailable()
  }

  private async transaction<T>(operation: (tx: QueryRunner) => Promise<T>): Promise<T> {
    if (!this.cipher.keyIds.length) throw unavailable()
    const tx = this.source.createQueryRunner('master')
    try {
      await tx.connect()
      await tx.startTransaction()
      await tx.query("SET LOCAL lock_timeout = '5s'")
      const result = await operation(tx)
      await tx.commitTransaction()
      return result
    } catch (error) {
      if (tx.isTransactionActive) await tx.rollbackTransaction().catch(() => undefined)
      const violation = error as { code?: string; constraint?: string }
      if (error instanceof HttpException) throw error
      if (violation.code === '23505' && violation.constraint === 'outbound_proxy_org_name_unique') {
        throw new ConflictException('Proxy name already exists')
      }
      if (violation.constraint === 'box_proxy_owner_fk' || violation.code === '55P03') throw conflict()
      // Query failures may include parameter values. Shared loggers and interceptors see only fixed errors.
      throw unavailable()
    } finally {
      await tx.release().catch(() => undefined)
    }
  }
}
