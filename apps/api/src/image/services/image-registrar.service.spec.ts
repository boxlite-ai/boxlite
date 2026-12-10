/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ImageRegistrarService } from './image-registrar.service'

function queryBuilder(raw: unknown[]) {
  const builder: any = {}
  for (const method of [
    'insert',
    'into',
    'values',
    'orUpdate',
    'orIgnore',
    'returning',
    'select',
    'where',
    'andWhere',
  ]) {
    builder[method] = jest.fn(() => builder)
  }
  builder.execute = jest.fn().mockResolvedValue({ raw })
  builder.getRawOne = jest.fn().mockResolvedValue(raw[0])
  return builder
}

describe('ImageRegistrarService cache invalidation', () => {
  function makeService(versionInserted: boolean, aliasInserted: boolean) {
    const image = queryBuilder([{ id: 'image-1' }])
    const versionUpsert = queryBuilder([{ id: 'version-1', inserted: versionInserted }])
    const version = queryBuilder([{ id: 'version-1' }])
    const alias = queryBuilder(aliasInserted ? [{ id: 'alias-1' }] : [])
    const manager = {
      exists: jest.fn().mockResolvedValue(true),
      createQueryBuilder: jest
        .fn()
        .mockReturnValueOnce(image)
        .mockReturnValueOnce(versionUpsert)
        .mockReturnValueOnce(version)
        .mockReturnValueOnce(alias),
      insert: jest.fn().mockResolvedValue(undefined),
    }
    const dataSource = { transaction: jest.fn(async (callback) => callback(manager)) }
    const imageResolver = { invalidateOrganization: jest.fn().mockResolvedValue(undefined) }
    const registrar = new ImageRegistrarService(dataSource as any, { remember: jest.fn() } as any, imageResolver as any)
    return { registrar, imageResolver, versionUpsert }
  }

  it.each([
    [true, false, true],
    [false, true, true],
    [false, false, false],
  ])(
    'invalidates after a real catalog change only (version inserted=%s, alias inserted=%s)',
    async (versionInserted, aliasInserted, shouldInvalidate) => {
      const { registrar, imageResolver, versionUpsert } = makeService(versionInserted, aliasInserted)

      await registrar.onBoxStarted(
        'org-1',
        { ref: 'quay.io/acme/app:v1', isOrgOwned: true },
        { digest: `sha256:${'a'.repeat(64)}`, sizeBytes: 4096 },
      )

      expect(versionUpsert.returning).toHaveBeenCalledWith('id, (xmax = 0) AS "inserted"')
      if (shouldInvalidate) expect(imageResolver.invalidateOrganization).toHaveBeenCalledWith('org-1')
      else expect(imageResolver.invalidateOrganization).not.toHaveBeenCalled()
    },
  )

  // A tag-only ref whose version row cannot be found yet still credits the
  // invalidation to the version upsert, not to the missing alias.
  it.each([true, false])(
    'keeps the version-upsert verdict when the version row is missing (inserted=%s)',
    async (versionInserted) => {
      const image = queryBuilder([{ id: 'image-1' }])
      const versionUpsert = queryBuilder([{ id: 'version-1', inserted: versionInserted }])
      const version = queryBuilder([])
      const manager = {
        exists: jest.fn().mockResolvedValue(true),
        createQueryBuilder: jest
          .fn()
          .mockReturnValueOnce(image)
          .mockReturnValueOnce(versionUpsert)
          .mockReturnValueOnce(version),
        insert: jest.fn().mockResolvedValue(undefined),
      }
      const dataSource = { transaction: jest.fn(async (callback) => callback(manager)) }
      const imageResolver = { invalidateOrganization: jest.fn().mockResolvedValue(undefined) }
      const registrar = new ImageRegistrarService(
        dataSource as any,
        { remember: jest.fn() } as any,
        imageResolver as any,
      )

      await registrar.onBoxStarted(
        'org-1',
        { ref: 'quay.io/acme/app:v1', isOrgOwned: true },
        { digest: `sha256:${'a'.repeat(64)}`, sizeBytes: 4096 },
      )

      if (versionInserted) expect(imageResolver.invalidateOrganization).toHaveBeenCalledWith('org-1')
      else expect(imageResolver.invalidateOrganization).not.toHaveBeenCalled()
    },
  )
})
