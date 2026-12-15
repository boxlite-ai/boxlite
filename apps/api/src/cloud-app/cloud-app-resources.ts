import { assertProvisioningAllowed } from './engine/billing'
import { Injectable, NotFoundException } from '@nestjs/common'
import { DataSource } from 'typeorm'
import { BoxService } from '../box/services/box.service'
import type { BoxDto } from '../box/dto/box.dto'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { BoxState } from '../box/enums/box-state.enum'
import { VolumeService } from '../box/services/volume.service'
import { TunnelService } from '../box/services/tunnel.service'
import { BoxStateWaiterService } from '../box/services/box-state-waiter.service'
import { OrganizationService } from '../organization/services/organization.service'
import { CommerceBoxLimitService } from '../boxlite-rest/commerce-box-limit.service'
import { createBoxToCreateBox, boxToBoxResponse } from '../boxlite-rest/mappers/box-to-box.mapper'
import { Context } from '../common/context/context'
import { EncryptionService } from '../encryption/encryption.service'
import type { BoxliteClient, BoxInfo, CreateBoxRequest } from './engine/boxlite'
import type { AppBoxes, AppVolumes } from './engine/ctx'

@Injectable()
export class CloudAppResources {
  constructor(
    private readonly boxes: BoxService,
    private readonly volumes: VolumeService,
    private readonly tunnels: TunnelService,
    private readonly waiter: BoxStateWaiterService,
    private readonly organizations: OrganizationService,
    private readonly limits: CommerceBoxLimitService,
    private readonly database: DataSource,
    private readonly encryption: EncryptionService,
  ) {}

  forOrganization(organizationId: string): BoxliteClient {
    const organization = async () => {
      const value = await this.organizations.findOne(organizationId)
      if (!value) throw new NotFoundException('Organization not found')
      this.organizations.assertOrganizationIsNotSuspended(value)
      return value
    }
    const info = (box: BoxDto): BoxInfo => {
      const response = boxToBoxResponse(box)
      return { id: response.box_id, name: response.name, status: response.status }
    }
    return {
      createBox: async (request: CreateBoxRequest, environmentId: string) => {
        const org = await organization()
        assertProvisioningAllowed(organizationId, environmentId)
        const maxCreatedBoxes = await this.limits.resolveMaxCreatedBoxes(organizationId)
        const dto = createBoxToCreateBox(request)
        dto.labels = { 'boxlite.io/managed-by': 'cloud-app' }
        assertProvisioningAllowed(organizationId, environmentId)
        const box = await this.boxes.create(dto, org, Context.user(), {
          maxCreatedBoxes,
          appEnvironmentId: environmentId,
          checkBillingAdmission: () => assertProvisioningAllowed(organizationId, environmentId),
        })
        return info(await this.waiter.waitForStarted(box.id, organizationId, 120))
      },
      getBox: async (id) => {
        try {
          const box = await this.boxes.findOneByIdOrName(id, organizationId, true)
          if (box.state === BoxState.DESTROYED) return null
          if (box.state === BoxState.ERROR && box.desiredState === BoxDesiredState.DESTROYED) return null
          return info(await this.boxes.toBoxDto(box))
        } catch (error) {
          if (error instanceof NotFoundException) return null
          throw error
        }
      },
      startBox: async (id, environmentId) => {
        const org = await organization()
        const checkBillingAdmission = () => assertProvisioningAllowed(organizationId, environmentId)
        checkBillingAdmission()
        await this.boxes.start(id, org, Context.user(), { checkBillingAdmission })
        await this.waiter.waitForStarted(id, organizationId, 120)
      },
      stopBox: async (id) => {
        await this.boxes.stop(id, organizationId, Context.user())
      },
      deleteBox: async (id) => {
        try {
          await this.boxes.destroy(id, organizationId, Context.user())
        } catch (error) {
          if (!(error instanceof NotFoundException)) throw error
        }
        await this.database.query('DELETE FROM cloud_app.box_tunnels WHERE box_id = $1 AND organization_id = $2', [
          id,
          organizationId,
        ])
      },
      tunnel: async (id, port) => {
        await this.boxes.findOneByIdOrName(id, organizationId)
        const [existing] = await this.database.query(
          'SELECT url FROM cloud_app.box_tunnels WHERE box_id = $1 AND organization_id = $2',
          [id, organizationId],
        )
        if (existing) return existing.url
        let access = await this.tunnels.prepare(id, port, false)
        if (!access.token || access.token.includes('*')) {
          await this.tunnels.revoke(id, port)
          access = await this.tunnels.prepare(id, port, false)
        }
        const url = await this.boxes.getNetworkTunnelUrl(id, organizationId, port)
        const token = await this.encryption.encrypt(access.token)
        await this.database.query(
          'INSERT INTO cloud_app.box_tunnels (box_id, organization_id, url, encrypted_token) VALUES ($1, $2, $3, $4) ON CONFLICT (box_id) DO UPDATE SET url = EXCLUDED.url, encrypted_token = EXCLUDED.encrypted_token',
          [id, organizationId, url, token],
        )
        return url
      },
    }
  }

  boxesForOrganization(organizationId: string): AppBoxes {
    return {
      list: async (app, environment, operation = 'cleanup') => {
        if (app.org_id !== organizationId || (environment && environment.app_id !== app.id)) {
          throw new NotFoundException('App environment not found')
        }
        const boxes: { id: string }[] = await this.database.query(
          `SELECT id FROM box WHERE "organizationId" = $1 AND app_id = $2
           AND ($3::text IS NULL OR environment_id = $3) AND "desiredState" <> 'destroyed'
           AND (NOT $4::boolean OR (
             (state <> 'stopped' OR "desiredState" <> 'stopped') AND (state <> 'error' OR id = $5)
           ))
           ORDER BY "createdAt", id`,
          [organizationId, app.id, environment?.id ?? null, operation === 'sleep', environment?.active_box_id ?? null],
        )
        return boxes.map((box) => box.id)
      },
    }
  }

  volumesForOrganization(organizationId: string): AppVolumes {
    return {
      list: async (app, environment) => {
        if (app.org_id !== organizationId || environment.app_id !== app.id) {
          throw new NotFoundException('App environment not found')
        }
        return (
          await this.volumes.findAllForApp(organizationId, {
            appId: app.id,
            environmentId: environment.id,
          })
        ).map((volume) => ({ id: volume.id, name: volume.name, state: volume.state }))
      },
      create: async (app, environment, name) => {
        if (app.org_id !== organizationId || environment.app_id !== app.id) {
          throw new NotFoundException('App environment not found')
        }
        assertProvisioningAllowed(organizationId, environment.id)
        const organization = await this.organizations.findOne(organizationId)
        if (!organization) throw new NotFoundException('Organization not found')
        const volume = await this.volumes.create(organization, { name }, Context.user(), {
          appId: app.id,
          environmentId: environment.id,
        })
        await this.volumes.waitForReady(volume.id, 120)
        return { id: volume.id, name: volume.name }
      },
      remove: async (app, environment, id) => {
        const volume = await this.volumes.findOne(id)
        if (
          app.org_id !== organizationId ||
          environment.app_id !== app.id ||
          volume.organizationId !== organizationId ||
          volume.targetType !== 'app' ||
          volume.appId !== app.id ||
          volume.environmentId !== environment.id
        ) {
          throw new NotFoundException('App volume not found')
        }
        await this.volumes.delete(id, Context.user(), true)
      },
    }
  }

  async tunnelHeaders(url: string): Promise<Record<string, string>> {
    const [tunnel] = await this.database.query('SELECT encrypted_token FROM cloud_app.box_tunnels WHERE url = $1', [
      url,
    ])
    if (!tunnel) throw new NotFoundException('App tunnel not found')
    return { 'X-BoxLite-Access-Token': await this.encryption.decrypt(tunnel.encrypted_token) }
  }
}
