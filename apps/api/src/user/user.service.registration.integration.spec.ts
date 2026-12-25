/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiKey } from '../api-key/api-key.entity'
import { LinkedIdentityService } from './linked-identity.service'
import { randomUUID } from 'node:crypto'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { LegalVersionService } from '../config/legal-version.service'
import { EventEmitter2, EventEmitterModule } from '@nestjs/event-emitter'
import { Test, TestingModule } from '@nestjs/testing'
import { getRepositoryToken } from '@nestjs/typeorm'
import type { Request, Response } from 'express'
import { DataSource } from 'typeorm'
import { JwtStrategy } from '../auth/jwt.strategy'
import type { LoginEventRecorder } from '../auth/login-event.recorder'
import type { RegistrationRequest } from '../auth/registration-jwt.guard'
import { RegistrationController } from '../auth/registration.controller'
import { RegistrationService } from '../auth/registration.service'
import { TurnstileService } from '../auth/turnstile.service'
import { RedisLockProvider } from '../box/common/redis-lock.provider'
import { BoxRepository } from '../box/repositories/box.repository'
import { CommerceInternalClient } from '../commerce/commerce-internal.client'
import { Context } from '../common/context/context'
import { CustomNamingStrategy } from '../common/utils/naming-strategy.util'
import { TypedConfigService } from '../config/typed-config.service'
import { EncryptionService } from '../encryption/encryption.service'
import { OrganizationEvents } from '../organization/constants/organization-events.constant'
import { Organization } from '../organization/entities/organization.entity'
import { OrganizationInvitation } from '../organization/entities/organization-invitation.entity'
import { OrganizationRole } from '../organization/entities/organization-role.entity'
import { OrganizationUser } from '../organization/entities/organization-user.entity'
import { OrganizationMemberRole } from '../organization/enums/organization-member-role.enum'
import { OrganizationService } from '../organization/services/organization.service'
import { RegionService } from '../region/services/region.service'
import { SystemRole } from './enums/system-role.enum'
import { UserCreatedEvent } from './events/user-created.event'
import { User } from './user.entity'
import { RegistrationConsent } from './registration-consent.entity'
import { AddLinkedRegistrationPending1797465600000 } from '../migrations/pre-deploy/1797465600000-add-linked-registration-pending-migration'
import { AddRegistrationConsent1795392000000 } from '../migrations/pre-deploy/1795392000000-add-registration-consent-migration'
import { UserService } from './user.service'

jest.setTimeout(60000)
const integration = process.env.DB_HOST ? describe : describe.skip

integration.each(['user_id_pk', 'PK_cace4a159ff9f2512dd42373760'])(
  'UserService registration transaction with primary key %s (real PostgreSQL)',
  (primaryKey) => {
    const schema = `user_registration_${process.pid}_${randomUUID().replaceAll('-', '')}`
    let db: DataSource
    const versions = { tosVersion: '2026-11-17', privacyVersion: '2026-10-10' }
    let module: TestingModule
    let service: UserService
    let events: EventEmitter2
    let createDefaultOrganization: jest.SpyInstance
    const resolveReferralCode = jest.fn<Promise<string>, [string]>()

    beforeAll(async () => {
      const entities = [ApiKey, User, Organization, OrganizationUser, OrganizationRole, OrganizationInvitation]
      db = await new DataSource({
        type: 'postgres',
        host: process.env.DB_HOST,
        port: Number(process.env.DB_PORT || 5432),
        username: process.env.DB_USERNAME,
        password: process.env.DB_PASSWORD,
        database: process.env.DB_DATABASE,
        schema,
        entities,
        namingStrategy: new CustomNamingStrategy(),
        synchronize: false,
        migrations: [AddRegistrationConsent1795392000000, AddLinkedRegistrationPending1797465600000],
        extra: { options: `-c search_path=${schema},public -c statement_timeout=10000` },
      }).initialize()
      await db.query(`CREATE SCHEMA "${schema}"`)
      await db.synchronize()
      // Recreate the pre-deploy schema before exercising the additive migration.
      await db.query('ALTER TABLE "user" DROP COLUMN "registration_consent_pending"')
      await db.runMigrations()
      db.setOptions({ entities: [...entities, RegistrationConsent] })
      await db.destroy()
      await db.initialize()
      if (primaryKey !== 'user_id_pk') {
        await db.query(`ALTER TABLE "${schema}"."user" RENAME CONSTRAINT "user_id_pk" TO "${primaryKey}"`)
      }
    })

    afterAll(async () => {
      if (!db?.isInitialized) return
      try {
        await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
      } finally {
        await db.destroy()
      }
    })

    async function startApiServices() {
      module = await Test.createTestingModule({
        imports: [EventEmitterModule.forRoot()],
        providers: [
          UserService,
          LinkedIdentityService,
          { provide: CommerceInternalClient, useValue: { isConfigured: () => true, resolveReferralCode } },
          OrganizationService,
          { provide: DataSource, useValue: db },
          { provide: getRepositoryToken(User), useValue: db.getRepository(User) },
          { provide: getRepositoryToken(Organization), useValue: db.getRepository(Organization) },
          { provide: BoxRepository, useValue: {} },
          { provide: TypedConfigService, useValue: { get: () => false, getOrThrow: () => false } },
          {
            provide: getRedisConnectionToken(),
            useValue: { eval: async () => 1, del: async () => 1, set: async () => 'OK' },
          },
          { provide: RedisLockProvider, useValue: { lock: async () => false } },
          { provide: RegionService, useValue: {} },
          { provide: EncryptionService, useValue: {} },
        ],
      }).compile()
      await module.init()
      events = module.get(EventEmitter2)
      service = module.get(UserService)
      createDefaultOrganization = jest.spyOn(module.get(OrganizationService), 'handleUserCreatedEvent')
    }

    beforeEach(async () => {
      await db.getRepository(RegistrationConsent).deleteAll()
      await db.getRepository(Organization).deleteAll()
      await db.getRepository(User).deleteAll()
      await startApiServices()
    })

    afterEach(async () => {
      await module?.close()
      resolveReferralCode.mockReset()
      jest.restoreAllMocks()
    })

    it('attributes only the default organization created at sign-up, including after a duplicate registration', async () => {
      const organizations = db.getRepository(Organization)
      const memberships = db.getRepository(OrganizationUser)
      const inviter = await service.create({ id: 'inviter', name: 'Inviter' }, Context.user())
      const invitingOrganization = await organizations.findOneByOrFail({ createdBy: inviter.id })
      resolveReferralCode.mockResolvedValueOnce(invitingOrganization.id).mockResolvedValueOnce(randomUUID())

      const invitee = { id: 'invitee', name: 'Invitee', email: 'invitee@gmail.com' }
      const user = await service.create(invitee, Context.user(), 'ABCD2345EF')
      const other = await module.get(OrganizationService).create({ name: 'Another organization' }, user.id)
      await expect(service.create(invitee, Context.user(), 'WXYZ2345EF')).rejects.toMatchObject({ status: 409 })

      const owner = await memberships.findOneByOrFail({ userId: user.id, isDefaultForUser: true })
      expect(await organizations.findOneByOrFail({ id: owner.organizationId })).toMatchObject({
        referredByOrganizationId: invitingOrganization.id,
      })
      expect(await organizations.findOneByOrFail({ id: other.id })).toMatchObject({ referredByOrganizationId: null })
      expect(invitingOrganization).toMatchObject({ referredByOrganizationId: null })

      const organizationService = module.get(OrganizationService)
      await expect(organizationService.countReferredOrganizations(invitingOrganization.id)).resolves.toBe(1)
      await expect(organizationService.countReferredOrganizations(other.id)).resolves.toBe(0)
      resolveReferralCode.mockResolvedValueOnce(invitingOrganization.id)
      await service.create({ id: 'second', name: 'Second' }, Context.user(), 'ABCD2345EF')
      await expect(organizationService.countReferredOrganizations(invitingOrganization.id)).resolves.toBe(2)
    })

    it.each([
      ['ordinary', false],
      ['Turnstile', true],
    ])('records the referral from the %s registration entry point', async (_mode, protectedRegistration) => {
      const organizations = db.getRepository(Organization)
      const inviter = await service.create({ id: 'inviter', name: 'Inviter' }, Context.user())
      const invitingOrganization = await organizations.findOneByOrFail({ createdBy: inviter.id })
      resolveReferralCode.mockResolvedValueOnce(invitingOrganization.id)

      const identity = { sub: 'auth0|invitee', name: 'Invitee', email: 'invitee@gmail.com', email_verified: true }
      const headers = new Headers({ 'X-BoxLite-Referral-Code': '7KMNP4XZQ2' })
      const request = {
        get: (name: string) => headers.get(name) ?? undefined,
        registrationIdentity: identity,
      } as unknown as RegistrationRequest
      const config = {
        get: (key: string) => key === 'turnstile' && protectedRegistration,
        getOrThrow: () => undefined,
      } as unknown as TypedConfigService
      const loginEvents = { recordFirstUse: jest.fn() } as unknown as LoginEventRecorder
      const jwt = new JwtStrategy(
        {
          issuer: 'https://issuer.example.test/',
          audience: 'boxlite-api',
          jwksUri: 'https://issuer.example.test/jwks',
        },
        service,
        config,
        loginEvents,
      )

      if (protectedRegistration) {
        await expect(jwt.validate(request, identity)).rejects.toMatchObject({
          response: { code: 'registration_required' },
        })
        expect(await db.getRepository(User).existsBy({ id: identity.sub })).toBe(false)
        const verify = jest.fn()
        const registration = new RegistrationService(
          service,
          { verify } as unknown as TurnstileService,
          config,
          loginEvents,
          new LegalVersionService(config),
        )
        const response = { status: jest.fn() } as unknown as Response
        await new RegistrationController(registration).register(request, { turnstileToken: 'challenge' }, response)
        expect(verify).toHaveBeenCalledWith('challenge')
        expect(response.status).toHaveBeenCalledWith(201)
      } else {
        await expect(jwt.validate(request, identity)).resolves.toMatchObject({ userId: identity.sub })
      }

      expect(resolveReferralCode).toHaveBeenCalledTimes(1)
      expect(resolveReferralCode).toHaveBeenCalledWith('7KMNP4XZQ2')
      const owner = await db.getRepository(OrganizationUser).findOneByOrFail({
        userId: identity.sub,
        isDefaultForUser: true,
        role: OrganizationMemberRole.OWNER,
      })
      expect(await organizations.findOneByOrFail({ id: owner.organizationId })).toMatchObject({
        createdBy: identity.sub,
        referredByOrganizationId: invitingOrganization.id,
      })
    })

    it('rejects a duplicate ID with 409 without changing the user or emitting another creation event', async () => {
      const original = await service.create(
        { id: 'existing', name: 'Original', email: 'original@gmail.com' },
        Context.admin(),
      )
      createDefaultOrganization.mockClear()

      await expect(
        service.create({ id: original.id, name: 'Replacement', email: 'replacement@gmail.com' }, Context.admin()),
      ).rejects.toMatchObject({
        status: 409,
        response: { code: 'user_already_exists' },
        cause: { driverError: { code: '23505', constraint: primaryKey } },
      })

      expect(await db.getRepository(User).findOneByOrFail({ id: original.id })).toEqual(original)
      expect(createDefaultOrganization).not.toHaveBeenCalled()
      expect(await db.getRepository(Organization).count()).toBe(1)
      expect(await db.getRepository(OrganizationUser).count()).toBe(1)
    })

    it('commits one user, default organization and owner for concurrent requests with the same ID', async () => {
      const results = await Promise.allSettled([
        service.create({ id: 'concurrent', name: 'First', email: 'first@gmail.com' }, Context.user()),
        service.create({ id: 'concurrent', name: 'Second', email: 'second@gmail.com' }, Context.user()),
      ])
      const winners = results.filter((result) => result.status === 'fulfilled')
      const losers = results.filter((result) => result.status === 'rejected')

      expect(winners).toHaveLength(1)
      expect(losers).toHaveLength(1)
      expect(losers[0].reason).toMatchObject({ status: 409, response: { code: 'user_already_exists' } })
      expect(await db.getRepository(User).findOneByOrFail({ id: 'concurrent' })).toEqual(winners[0].value)
      expect(createDefaultOrganization).toHaveBeenCalledTimes(1)
      expect(await db.getRepository(User).count()).toBe(1)
      expect(await db.getRepository(Organization).count()).toBe(1)
      expect(await db.getRepository(OrganizationUser).findOneByOrFail({ userId: 'concurrent' })).toMatchObject({
        role: OrganizationMemberRole.OWNER,
        isDefaultForUser: true,
      })
    })

    it('passes database defaults to the organization event and returns them to the caller', async () => {
      const user = await service.create({ id: 'defaults', name: 'Default User' }, Context.admin())
      const event = createDefaultOrganization.mock.calls[0][0] as UserCreatedEvent

      expect(user).toMatchObject({
        role: SystemRole.USER,
        email: '',
        emailVerified: false,
        createdAt: expect.any(Date),
      })
      expect(event.user).toEqual(user)
      expect(await db.getRepository(Organization).findOneByOrFail({ createdBy: user.id })).toMatchObject({
        suspended: true,
        suspensionReason: 'Please verify your email address',
      })
    })

    it.each(['unsigned', 'signed', 'existing', 'disabled'])('checks registration after adoption (%s)', async (mode) => {
      const identity = { sub: 'primary', email: 'primary@gmail.com' }
      const legal = { ...versions, tosUrl: 'https://example.com/terms', privacyUrl: 'https://example.com/privacy' }
      const config = module.get(TypedConfigService)
      let enabled = mode !== 'disabled'
      jest.spyOn(config, 'get').mockImplementation((key) => (key === 'legal' && enabled ? legal : undefined))
      const events = { recordFirstUse: jest.fn() } as unknown as LoginEventRecorder
      const jwt = new JwtStrategy(
        { issuer: 'https://example.com/', audience: 'api', jwksUri: 'https://example.com/jwks' },
        service,
        config,
        events,
      )
      const validate = () => jwt.validate({ get: () => undefined } as unknown as Request, identity)
      const required = { status: 403, response: { code: 'registration_required' } }
      const records = db.getRepository(RegistrationConsent)
      await service.create(
        { id: 'secondary', name: 'Secondary' },
        Context.user(),
        undefined,
        mode === 'signed' ? versions : undefined,
      )
      const original = await records.find()
      const org = await db.getRepository(Organization).findOneByOrFail({ createdBy: 'secondary' })
      if (mode === 'existing') await service.create({ id: identity.sub, name: 'Primary' }, Context.user())
      else if (enabled) await expect(validate()).rejects.toMatchObject(required)
      await module.get(LinkedIdentityService).adopt(identity.sub, 'secondary')
      expect(await records.find()).toEqual(original)
      if (enabled && mode !== 'existing') {
        await expect(validate()).rejects.toMatchObject(required)
        const registration = new RegistrationService(
          service,
          new TurnstileService(config),
          config,
          events,
          new LegalVersionService(config),
        )
        await expect(registration.register(identity, {})).rejects.toMatchObject({
          response: { code: 'consent_required' },
        })
        await expect(validate()).rejects.toMatchObject(required)
        await Promise.all([1, 2].map(() => registration.register(identity, { accepted: true, ...versions })))
        expect(await records.find()).toEqual(
          expect.arrayContaining([...original, expect.objectContaining({ userId: identity.sub, ...versions })]),
        )
        expect(await records.count()).toBe(original.length + 1)
        expect(await db.getRepository(Organization).count()).toBe(1)
        expect(await db.getRepository(OrganizationUser).findBy({ userId: identity.sub })).toMatchObject([
          { organizationId: org.id, isDefaultForUser: true },
        ])
      }
      enabled = true
      await expect(validate()).resolves.toMatchObject({ userId: identity.sub })
    })

    it('keeps the original consent across authenticated refresh, re-login and API service restart', async () => {
      const identity = { sub: 'consenting', name: 'Consenting', email: 'new@gmail.com', email_verified: true }
      const legal = { ...versions, tosUrl: 'https://example.com/terms', privacyUrl: 'https://example.com/privacy' }
      const config = {
        get: (key: string) => (key === 'legal' ? legal : undefined),
        getOrThrow: () => undefined,
      } as unknown as TypedConfigService
      const loginEvents = { recordFirstUse: jest.fn() } as unknown as LoginEventRecorder
      const registration = new RegistrationService(
        service,
        new TurnstileService(config),
        config,
        loginEvents,
        new LegalVersionService(config),
      )
      const validateSession = (issuedAt: number) =>
        new JwtStrategy(
          { issuer: 'https://example.com/', audience: 'api', jwksUri: 'https://example.com/jwks' },
          service,
          config,
          loginEvents,
        ).validate({ get: () => undefined } as unknown as Request, { ...identity, iat: issuedAt })

      await expect(validateSession(1)).rejects.toMatchObject({ response: { code: 'registration_required' } })
      const results = await Promise.all([
        registration.register(identity, { accepted: true, ...versions }),
        registration.register(identity, { accepted: true, ...versions }),
      ])
      expect(results.map(({ created }) => created).sort()).toEqual([false, true])
      const original = await db.getRepository(RegistrationConsent).findOneByOrFail({ userId: identity.sub })
      expect(original).toMatchObject({ ...versions, acceptedAt: expect.any(Date) })
      await expect(registration.register(identity, { accepted: true, ...versions })).resolves.toMatchObject({
        created: false,
      })
      await expect(validateSession(1)).resolves.toMatchObject({ userId: identity.sub })
      expect(await db.getRepository(RegistrationConsent).find()).toEqual([original])
      await expect(validateSession(2)).resolves.toMatchObject({ userId: identity.sub })
      expect(await db.getRepository(RegistrationConsent).find()).toEqual([original])

      await module.close()
      await db.destroy()
      await db.initialize()
      await startApiServices()
      await expect(validateSession(3)).resolves.toMatchObject({ userId: identity.sub })
      expect(await db.getRepository(RegistrationConsent).find()).toEqual([original])
    })

    it('rolls back local registration when consent cannot be inserted', async () => {
      await db.query(`ALTER TABLE "registration_consent" ADD CONSTRAINT "test_reject_consent" CHECK (false)`)
      try {
        await expect(
          service.create({ id: 'consent-failure', name: 'Failure' }, Context.user(), undefined, versions),
        ).rejects.toMatchObject({ driverError: { constraint: 'test_reject_consent' } })
        expect(await db.getRepository(User).count()).toBe(0)
        expect(await db.getRepository(Organization).count()).toBe(0)
        expect(await db.getRepository(OrganizationUser).count()).toBe(0)
        expect(await db.getRepository(RegistrationConsent).count()).toBe(0)
      } finally {
        await db.query(`ALTER TABLE "registration_consent" DROP CONSTRAINT "test_reject_consent"`)
      }
    })

    it('rolls back the user, organization and owner when organization creation fails', async () => {
      const failure = new Error('organization creation failed')
      events.on(OrganizationEvents.CREATED, async () => {
        throw failure
      })

      await expect(service.create({ id: 'rollback', name: 'Rollback' }, Context.user())).rejects.toBe(failure)

      expect(await db.getRepository(User).count()).toBe(0)
      expect(await db.getRepository(Organization).count()).toBe(0)
      expect(await db.getRepository(OrganizationUser).count()).toBe(0)
    })
  },
)
