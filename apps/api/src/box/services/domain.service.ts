/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException, ConflictException, HttpException, Injectable, NotFoundException } from '@nestjs/common'
import { InjectDataSource } from '@nestjs/typeorm'
import { DataSource, EntityManager } from 'typeorm'
import { TypedConfigService } from '../../config/typed-config.service'
import { DNS_LABEL_MAX_LENGTH } from '../../config/configuration'
import { BadRequestError } from '../../exceptions/bad-request.exception'
import { RegionService } from '../../region/services/region.service'
import { Box } from '../entities/box.entity'
import { Domain, DomainTarget } from '../entities/domain.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { isBoxCommerciallyAdmitted } from '../utils/box-admission.util'
import { noEffect } from '../../common/replay-no-effect'
import { CUSTOM_DOMAIN_READY_SQL } from './custom-domain-policy'
import { DomainWritePermissions, requireDomainDeletePermission } from './domain-permissions'
import { domainQuota } from './domain-quota'
import {
  CustomDomainSubscriptionService,
  customDomainStatus,
  DomainSubscriptionGrant,
  requireDomainSubscription,
} from './custom-domain-subscription.service'
import {
  DomainCountLimitReachedError,
  DomainNotOwnedError,
  PlatformDomainNotConfiguredError,
  RegionNotSupportedError,
  SubdomainTakenError,
  SubdomainTooShortError,
} from '../errors/domain.error'

/**
 * REST collection names remain reserved alongside the platform's own labels.
 * The controller spec derives this list from registered routes to keep that
 * naming policy consistent when a collection is added.
 */
export const REST_COLLECTION_NAMES: readonly string[] = [
  'apps',
  'boxes',
  'checkpoints',
  'domains',
  'images',
  'proxies',
  'volumes',
]

/**
 * Names under the app domain that would read as the platform's own or whose
 * shape collides with another kind of host. `^\d+-` is refused because
 * `3000-abc.<appDomain>` is also the shape of a legacy port-box host.
 */
export const RESERVED_PLATFORM_SUBDOMAINS: ReadonlySet<string> = new Set([
  'admin',
  'api',
  'app',
  'auth',
  'console',
  'dashboard',
  'docs',
  'login',
  'mail',
  'proxy',
  'status',
  'www',
  ...REST_COLLECTION_NAMES,
])
const SUBDOMAIN_PATTERN = /^[a-z0-9]([a-z0-9-]*[a-z0-9])?$/
const LEGACY_PORT_PREFIX = /^\d+-/
const APP_PREVIEW_LABEL = /^0-preview-([a-z2-7]{16})$/

/** A hostname the organization holds and its target, if any. */
export type HeldDomain = {
  hostname: string
  url: string
  target: DomainTarget | null
}

type StoredTarget = Pick<Domain, 'targetType' | 'boxId' | 'appId' | 'port'> & { environmentId?: string | null }

function managedDomainLimit(grant: DomainSubscriptionGrant): number {
  if (grant.status !== 'active' || grant.expiresAt <= Date.now() || grant.rank === undefined) return 0
  return grant.rank >= 2000 ? 5 : grant.rank >= 1000 ? 1 : 0
}

export type HeldDomains = {
  domains: (HeldDomain & Pick<Domain, 'kind'>)[]
  limit: number
  used: number
  remaining: number
  /** The shortest platform subdomain a new claim may use. */
  minLength: number
  domainSuffix: string | null
}

/**
 * Organization-owned hostnames route to Box ports or App environments.
 *
 * A name and a tunnel are separate resources. Binding records which box port
 * a name routes to. Claiming separately holds the organization row lock to enforce
 * the subscription allowance; binding neither declares the port public nor
 * needs it to be, and several names may route to one port. Unbinding is by
 * full hostname and keeps it held. Box destruction and tunnel revocation preserve
 * bindings while the organization exists; organization deletion releases its
 * names. Deletion releases the name and its target together. Resolution
 * returns that target; the preview controller applies the port's public access policy.
 */
@Injectable()
export class DomainService {
  constructor(
    @InjectDataSource() private readonly dataSource: DataSource,
    private readonly regionService: RegionService,
    private readonly configService: TypedConfigService,
    private readonly subscriptions: CustomDomainSubscriptionService,
  ) {}

  /**
   * The parent of every platform subdomain, or undefined where this deployment
   * has none. `appHost` is the hostname names are stored and resolved under;
   * `appDomain` may add the port a local proxy listens on, for the URL only.
   */
  appDomain(): { appDomain: string; appHost: string } | undefined {
    const appDomain = this.configService.get('domain.appDomain')
    const appHost = this.configService.get('domain.appHost')
    return appDomain && appHost ? { appDomain, appHost } : undefined
  }

  appPreviewUrl(environmentId: string): string {
    const platform = this.appDomain()
    if (!platform) throw new PlatformDomainNotConfiguredError()
    // Numeric prefixes are reserved against platform claims. Port zero is not a Box tunnel.
    const hostname = this.fullHostname(`0-preview-${environmentId.slice('env_'.length)}.${platform.appHost}`, 'Preview')
    return this.urlFor(hostname)
  }

  async resolveAppPreview(hostname: string): Promise<{ environmentId: string; organizationId: string } | null> {
    const platform = this.appDomain()
    if (!platform) return null
    const suffix = `.${platform.appHost}`
    if (!hostname.endsWith(suffix)) return null
    const label = APP_PREVIEW_LABEL.exec(hostname.slice(0, -suffix.length))
    if (!label) return null
    const environmentId = `env_${label[1]}`
    const [match] = await this.dataSource.query(
      `SELECT a.org_id AS "organizationId" FROM cloud_app.envs e
       JOIN cloud_app.apps a ON a.id = e.app_id
       WHERE e.id = $1 AND e.public_url = $2 AND a.deleted_at IS NULL
         AND NOT EXISTS (SELECT 1 FROM domain d WHERE d.hostname = $3)`,
      [environmentId, this.urlFor(hostname), hostname],
    )
    return match ? { environmentId, organizationId: match.organizationId } : null
  }

  /**
   * Validate reserved labels here. The new proxies collection also needs
   * an ownership lookup to preserve names held before it was reserved.
   */
  parseSubdomain(raw: string): string {
    const subdomain = raw.trim().toLowerCase()
    if (subdomain.length > DNS_LABEL_MAX_LENGTH || !SUBDOMAIN_PATTERN.test(subdomain)) {
      throw new BadRequestError(
        `Invalid subdomain "${raw}": use 1-${DNS_LABEL_MAX_LENGTH} lowercase letters, digits and hyphens, not starting or ending with a hyphen`,
      )
    }
    if (
      LEGACY_PORT_PREFIX.test(subdomain) ||
      (subdomain !== 'proxies' && RESERVED_PLATFORM_SUBDOMAINS.has(subdomain))
    ) {
      throw new BadRequestError(`Subdomain "${subdomain}" is reserved`)
    }
    return subdomain
  }

  /** Claim a short platform name without binding it or changing an existing target. */
  async claim(organizationId: string, rawName: string): Promise<HeldDomain> {
    const platform = this.appDomain()
    if (!platform) {
      throw new PlatformDomainNotConfiguredError()
    }
    const subdomain = this.parseSubdomain(rawName)
    const hostname = this.fullHostname(`${subdomain}.${platform.appHost}`, 'Claim')
    const grant = await this.subscriptions.refresh(organizationId)
    return this.dataSource.transaction(async (manager) => {
      await this.lockOrganization(manager, organizationId)
      const held = await manager.findOne(Domain, { where: { hostname } })
      if (held?.organizationId === organizationId) {
        return { hostname, url: this.urlFor(hostname), target: this.targetOf(held) }
      }
      if (RESERVED_PLATFORM_SUBDOMAINS.has(subdomain)) {
        throw new BadRequestError(`Subdomain "${subdomain}" is reserved`)
      }
      if (held) {
        throw new SubdomainTakenError(hostname)
      }
      const minLength = this.configService.getOrThrow('domain.platformSubdomainMinLength')
      if (subdomain.length < minLength) {
        throw new SubdomainTooShortError(subdomain, minLength)
      }
      const used = await manager.count(Domain, { where: { organizationId, kind: 'platform' } })
      const limit = managedDomainLimit(grant)
      if (used >= limit) {
        throw new DomainCountLimitReachedError(limit, used)
      }
      // Organizations lock different rows. The unique hostname resolves their
      // race without overwriting the winner's ownership or target.
      const claimed: { id: string }[] = await manager.query(
        `INSERT INTO "domain" ("hostname", "kind", "organization_id")
         VALUES ($1, 'platform', $2)
         ON CONFLICT ("hostname") DO NOTHING RETURNING "id"`,
        [hostname, organizationId],
      )
      if (claimed.length === 0) {
        throw new SubdomainTakenError(hostname)
      }
      return { hostname, url: this.urlFor(hostname), target: null }
    })
  }

  /** Route an already owned full hostname to a Box port; never allocate a name. */
  async bind(box: Box, port: number, rawDomain: string): Promise<HeldDomain> {
    const hostname = this.fullHostname(rawDomain, 'Bind')
    const [candidate] = await this.dataSource.query(
      `SELECT kind FROM domain WHERE hostname = $1 AND organization_id = $2`,
      [hostname, box.organizationId],
    )
    const grant = candidate?.kind === 'custom' ? await this.subscriptions.refresh(box.organizationId) : null
    if (grant) requireDomainSubscription(grant)
    return this.dataSource.transaction(async (manager) => {
      await this.lockOrganization(manager, box.organizationId)
      // Serialize target admission with destroy requests and physical deletion;
      // the controller's earlier Box lookup may already be stale.
      const current = await manager.findOne(Box, {
        where: { id: box.id, organizationId: box.organizationId },
        lock: { mode: 'pessimistic_write' },
      })
      if (!current || current.state === BoxState.DESTROYED || current.desiredState === BoxDesiredState.DESTROYED) {
        throw new NotFoundException(`Box ${box.id} not found`)
      }
      // A Box that has not cleared commercial admission is invisible to its
      // tenant everywhere else; binding a domain to it would route data-plane
      // traffic to a Box the tenant cannot use.
      if (!isBoxCommerciallyAdmitted(current)) {
        throw noEffect(new ConflictException('Box is not commercially admitted'))
      }
      await this.lockMovableDomain(manager, current.organizationId, hostname)
      await this.assertReachableFromPlatformProxy(current)
      const [, bound]: [unknown[], number] = await manager.query(
        `UPDATE "domain" AS d SET "box_id" = $3, "port" = $4, "target_type" = 'box', "app_id" = NULL, "environment_id" = NULL, "updated_at" = now()
         WHERE "hostname" = $1 AND "organization_id" = $2
           AND (d.kind = 'platform' OR ($5 AND $6::timestamptz > clock_timestamp() AND ${CUSTOM_DOMAIN_READY_SQL}))`,
        [
          hostname,
          current.organizationId,
          current.id,
          port,
          !!this.configService.get('customDomains.enabled'),
          grant ? new Date(grant.expiresAt) : null,
        ],
      )
      if (bound === 0) {
        const [held] = await manager.query(
          `SELECT d.kind FROM domain d
          WHERE d.hostname = $1 AND d.organization_id = $2`,
          [hostname, current.organizationId],
        )
        if (held?.kind === 'custom') {
          requireDomainSubscription(await this.subscriptions.read(current.organizationId))
          throw new HttpException(
            { code: 'domain_not_ready', message: 'Complete custom domain setup in Dashboard before binding.' },
            409,
          )
        }
        throw new DomainNotOwnedError(hostname)
      }
      return { hostname, url: this.urlFor(hostname), target: { type: 'box', box: current.id, port } }
    })
  }

  async bindApp(
    organizationId: string,
    appIdOrName: string,
    environment: string,
    rawDomain: string,
  ): Promise<HeldDomain> {
    const hostname = this.fullHostname(rawDomain, 'Bind')
    const [candidate] = await this.dataSource.query(
      `SELECT kind FROM domain WHERE hostname = $1 AND organization_id = $2`,
      [hostname, organizationId],
    )
    const grant = candidate?.kind === 'custom' ? await this.subscriptions.refresh(organizationId) : null
    if (grant) requireDomainSubscription(grant)
    return this.dataSource.transaction(async (manager) => {
      await this.lockOrganization(manager, organizationId)
      const [target] = await manager.query(
        `SELECT a.id AS app_id, e.id AS env_id FROM cloud_app.apps a
         JOIN cloud_app.envs e ON e.app_id = a.id
         WHERE a.org_id = $1 AND (a.id = $2 OR a.name = $2) AND a.deleted_at IS NULL
           AND (e.id = $3 OR e.name = $3) FOR UPDATE OF a, e`,
        [organizationId, appIdOrName, environment],
      )
      if (!target) throw new NotFoundException('App environment not found')
      await this.lockMovableDomain(manager, organizationId, hostname, target.app_id, target.env_id)
      const [, bound]: [unknown[], number] = await manager.query(
        `UPDATE "domain" AS d SET target_type = 'app', app_id = $3, environment_id = $4,
         box_id = NULL, port = NULL, updated_at = now()
         WHERE hostname = $1 AND organization_id = $2
           AND (d.kind = 'platform' OR ($5 AND $6::timestamptz > clock_timestamp() AND ${CUSTOM_DOMAIN_READY_SQL}))`,
        [
          hostname,
          organizationId,
          target.app_id,
          target.env_id,
          !!this.configService.get('customDomains.enabled'),
          grant ? new Date(grant.expiresAt) : null,
        ],
      )
      if (bound === 0) {
        const [held] = await manager.query(
          `SELECT d.kind FROM domain d
          WHERE d.hostname = $1 AND d.organization_id = $2`,
          [hostname, organizationId],
        )
        if (held?.kind === 'custom') {
          requireDomainSubscription(await this.subscriptions.read(organizationId))
          throw new HttpException(
            { code: 'domain_not_ready', message: 'Complete custom domain setup in Dashboard before binding.' },
            409,
          )
        }
        throw new DomainNotOwnedError(hostname)
      }
      return {
        hostname,
        url: this.urlFor(hostname),
        target: { type: 'app', app: target.app_id, environment: target.env_id },
      }
    })
  }

  async resolveAppEnvironment(appId: string, environmentId: string): Promise<string> {
    const [env] = await this.dataSource.query(
      `SELECT e.id FROM cloud_app.envs e JOIN cloud_app.apps a ON a.id = e.app_id
       WHERE e.id = $1 AND a.id = $2 AND a.deleted_at IS NULL`,
      [environmentId, appId],
    )
    if (!env) throw new NotFoundException('App environment not found')
    return env.id
  }

  /**
   * Release an exact hostname from its target, keeping the name
   * for the organization. A name the organization does not hold is a 404; one
   * already released is left as it is. The port's own declaration is untouched.
   */
  async unbind(organizationId: string, rawDomain: string): Promise<string> {
    const hostname = this.fullHostname(rawDomain, 'Unbind')
    await this.dataSource.transaction(async (manager) => {
      await this.lockMovableDomain(manager, organizationId, hostname)
      // TypeORM returns an UPDATE's rows and row count, including when the name was already unbound.
      const [, released]: [unknown[], number] = await manager.query(
        `UPDATE "domain" SET "box_id" = NULL, "app_id" = NULL, "environment_id" = NULL, "port" = NULL, "updated_at" = now()
         WHERE "hostname" = $1 AND "organization_id" = $2`,
        [hostname, organizationId],
      )
      if (released === 0) throw new NotFoundException(`This organization holds no domain ${hostname}`)
    })
    return hostname
  }

  async deleteManaged(organizationId: string, rawDomain: string, write: DomainWritePermissions): Promise<void> {
    const hostname = this.fullHostname(rawDomain, 'Delete')
    await this.dataSource.transaction(async (manager) => {
      const binding = await this.lockMovableDomain(manager, organizationId, hostname)
      if (binding?.kind !== 'platform') throw new DomainNotOwnedError(hostname)
      requireDomainDeletePermission(write, binding)
      await manager.delete(Domain, { organizationId, hostname, kind: 'platform' })
    })
  }

  /**
   * The stored typed target, or null for an unknown or unbound name.
   * Lookup is uncached and independent of the target's publication or access
   * policy. Callers admitting traffic must authorize the returned target.
   */
  async resolve(rawHostname: string): Promise<DomainTarget | null> {
    const hostname = rawHostname.trim().toLowerCase()
    const [candidate] = await this.dataSource.query(`SELECT kind, organization_id FROM domain WHERE hostname = $1`, [
      hostname,
    ])
    if (!candidate) return null
    const grant = candidate.kind === 'custom' ? await this.subscriptions.refresh(candidate.organization_id) : null
    if (grant && customDomainStatus(grant) !== 'active') return null
    // Authorization may await Commerce. Re-read the target and organization afterwards.
    const rows: StoredTarget[] = await this.dataSource.query(
      `SELECT target_type AS "targetType", box_id AS "boxId", app_id AS "appId", environment_id AS "environmentId", port
       FROM domain d WHERE hostname = $1 AND organization_id = $3
         AND (d.kind = 'platform' OR ($2 AND $4::timestamptz > clock_timestamp() AND ${CUSTOM_DOMAIN_READY_SQL}))`,
      [
        hostname,
        !!this.configService.get('customDomains.enabled'),
        candidate.organization_id,
        grant ? new Date(grant.expiresAt) : null,
      ],
    )
    if (rows.length === 0) {
      return null
    }
    return this.targetOf(rows[0])
  }

  async owned(organizationId: string, rawDomain: string): Promise<HeldDomain> {
    const hostname = this.fullHostname(rawDomain, 'Domain lookup')
    const rows: StoredTarget[] = await this.dataSource.query(
      `SELECT "target_type" AS "targetType", "box_id" AS "boxId", "app_id" AS "appId", "environment_id" AS "environmentId", "port"
       FROM "domain" WHERE "hostname" = $1 AND "organization_id" = $2`,
      [hostname, organizationId],
    )
    if (!rows[0]) throw new DomainNotOwnedError(hostname)
    return { hostname, url: this.urlFor(hostname), target: this.targetOf(rows[0]) }
  }

  /** Every held name, with an allowance that counts only platform names. */
  async listHeld(organizationId: string): Promise<HeldDomains> {
    const [organization] = await this.dataSource.query(`SELECT "id" FROM "organization" WHERE "id" = $1`, [
      organizationId,
    ])
    if (!organization) {
      throw new NotFoundException(`Organization ${organizationId} not found`)
    }
    const rows: (StoredTarget & Pick<Domain, 'hostname' | 'kind'>)[] = await this.dataSource.query(
      `SELECT "hostname", "kind", "target_type" AS "targetType", "box_id" AS "boxId", "app_id" AS "appId", "environment_id" AS "environmentId", "port" FROM "domain"
         WHERE "organization_id" = $1 ORDER BY "hostname"`,
      [organizationId],
    )
    const limit = managedDomainLimit(await this.subscriptions.refresh(organizationId))
    const used = rows.filter((row) => row.kind === 'platform').length
    return {
      domains: rows.map((row) => ({
        hostname: row.hostname,
        kind: row.kind,
        url: this.urlFor(row.hostname),
        target: this.targetOf(row),
      })),
      ...domainQuota(used, limit),
      minLength: this.configService.getOrThrow('domain.platformSubdomainMinLength'),
      domainSuffix: this.appDomain()?.appHost ?? null,
    }
  }

  private fullHostname(raw: string, operation: string): string {
    const hostname = raw.trim().toLowerCase().replace(/\.$/, '')
    if (
      !hostname.includes('.') ||
      hostname.length > 253 ||
      hostname.split('.').some((label) => label.length > DNS_LABEL_MAX_LENGTH || !SUBDOMAIN_PATTERN.test(label))
    ) {
      throw new BadRequestError(`${operation} requires a full hostname, such as demo.apps.example`)
    }
    return hostname
  }

  /** Default App URLs are part of environment identity; aliases remain freely rebindable. */
  private async lockMovableDomain(
    manager: EntityManager,
    organizationId: string,
    hostname: string,
    appId?: string,
    envId?: string,
  ): Promise<{ kind: Domain['kind']; app_id: string | null; box_id: string | null } | undefined> {
    const [binding] = await manager.query(
      'SELECT target_type, app_id, environment_id, box_id, kind FROM "domain" WHERE hostname = $1 AND organization_id = $2 FOR UPDATE',
      [hostname, organizationId],
    )
    if (binding?.target_type !== 'app' || !binding.environment_id) return binding
    const [environment] = await manager.query('SELECT public_url FROM cloud_app.envs WHERE id = $1 AND app_id = $2', [
      binding.environment_id,
      binding.app_id,
    ])
    if (
      environment?.public_url &&
      new URL(environment.public_url).hostname === hostname &&
      (appId !== binding.app_id || envId !== binding.environment_id)
    ) {
      throw new BadRequestException({
        code: 'app_domain_managed',
        message: 'The default App domain is managed by its environment and cannot be moved, unbound or deleted',
      })
    }
    return binding
  }

  private targetOf(row: StoredTarget): DomainTarget | null {
    if (row.targetType === 'app') {
      return row.appId === null
        ? null
        : { type: 'app', app: row.appId, ...(row.environmentId ? { environment: row.environmentId } : {}) }
    }
    return row.boxId === null ? null : { type: 'box', box: row.boxId, port: Number(row.port) }
  }

  /** The URL a stored hostname serves at: the app domain's port, if any, rejoins it here. */
  private urlFor(hostname: string): string {
    const platform = this.appDomain()
    const authority =
      platform && hostname.endsWith(`.${platform.appHost}`)
        ? `${hostname.slice(0, -platform.appHost.length)}${platform.appDomain}`
        : hostname
    return `${this.configService.getOrThrow('proxy.protocol')}://${authority}`
  }

  /**
   * The platform domain's wildcard record points at the stage's default proxy
   * only. A region served by a proxy of its own cannot be reached that way.
   */
  private async assertReachableFromPlatformProxy(box: Box): Promise<void> {
    const region = await this.regionService.findOne(box.region, true)
    if (!region?.proxyUrl) {
      return
    }
    const regionProxyHost = new URL(region.proxyUrl).host.toLowerCase()
    if (regionProxyHost !== this.configService.getOrThrow('proxy.domain').toLowerCase()) {
      throw new RegionNotSupportedError(box.region)
    }
  }

  /** Serialize claims so the count includes the preceding transaction's inserts. */
  private async lockOrganization(manager: EntityManager, organizationId: string): Promise<void> {
    await manager.query("SET LOCAL lock_timeout = '5s'")
    const [organization] = await manager.query(`SELECT "id" FROM "organization" WHERE "id" = $1 FOR UPDATE`, [
      organizationId,
    ])
    if (!organization) {
      throw new NotFoundException(`Organization ${organizationId} not found`)
    }
  }
}
