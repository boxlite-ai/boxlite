/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Organization } from '../../organization/entities/organization.entity'
import { ImageVersionState } from '../enums/image-version-state.enum'
import { ImageCatalogService } from './image-catalog.service'

function queryBuilder(raw: unknown[]) {
  const builder: any = {}
  for (const method of ['insert', 'into', 'values', 'orIgnore', 'returning']) builder[method] = jest.fn(() => builder)
  builder.execute = jest.fn().mockResolvedValue({ raw })
  return builder
}

describe('ImageCatalogService cache invalidation', () => {
  const organization = { id: 'org-1' } as Organization

  function makeService() {
    const imageResolver = { invalidateOrganization: jest.fn().mockResolvedValue(undefined) }
    const service = Object.create(ImageCatalogService.prototype) as ImageCatalogService
    Object.assign(service as any, { imageResolver })
    jest.spyOn(service as any, 'findRow').mockResolvedValue({ id: 'image-1', name: 'quay.io/acme/app' })
    return { service, imageResolver }
  }

  it('invalidates after creating an alias', async () => {
    const { service, imageResolver } = makeService()
    const alias = queryBuilder([{ id: 'alias-1' }])
    const manager = {
      findOne: jest.fn().mockResolvedValue({ id: 'version-1', state: ImageVersionState.READY }),
      createQueryBuilder: jest.fn(() => alias),
      insert: jest.fn().mockResolvedValue(undefined),
    }
    Object.assign(service as any, {
      aliasRepository: { manager: { transaction: jest.fn(async (callback) => callback(manager)) } },
    })
    jest.spyOn(service, 'get').mockResolvedValue({} as any)

    await service.createAlias(organization, 'quay.io/acme/app', 'stable', { versionId: 'version-1' }, null)

    expect(imageResolver.invalidateOrganization).toHaveBeenCalledWith('org-1')
  })

  it('invalidates after deleting an alias', async () => {
    const { service, imageResolver } = makeService()
    Object.assign(service as any, { aliasRepository: { delete: jest.fn().mockResolvedValue({ affected: 1 }) } })

    await service.deleteAlias(organization, 'quay.io/acme/app', 'stable')

    expect(imageResolver.invalidateOrganization).toHaveBeenCalledWith('org-1')
  })

  it('invalidates after deleting an image', async () => {
    const { service, imageResolver } = makeService()
    const manager = { query: jest.fn().mockResolvedValue([{ available: false }]), update: jest.fn() }
    const transaction = jest.fn(async (callback) => callback(manager))
    Object.assign(service, { imageRepository: { manager: { transaction } } })
    jest.spyOn(service as any, 'assertNoBoxUsing').mockResolvedValue(undefined)

    await service.delete(organization, 'quay.io/acme/app')

    expect(imageResolver.invalidateOrganization).toHaveBeenCalledWith('org-1')
  })
})
