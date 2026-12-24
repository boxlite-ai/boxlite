/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { DocumentBuilder, SwaggerModule } from '@nestjs/swagger'
import { Test } from '@nestjs/testing'
import { ConfigController } from './config.controller'

describe('GET /config', () => {
  it('publishes the Agents console flag as an optional boolean', async () => {
    const module = await Test.createTestingModule({ controllers: [ConfigController] })
      .useMocker(() => ({}))
      .compile()
    const app = module.createNestApplication()
    try {
      const { components, paths } = SwaggerModule.createDocument(app, new DocumentBuilder().build())
      expect(paths['/config'].get.responses[200]).toMatchObject({
        content: { 'application/json': { schema: { $ref: '#/components/schemas/BoxliteConfiguration' } } },
      })
      const schema = components.schemas.BoxliteConfiguration
      if (!('properties' in schema)) throw new Error('Missing configuration properties')
      expect(schema.properties.agentsConsoleEnabled).toMatchObject({ type: 'boolean' })
      expect(schema.required ?? []).not.toContain('agentsConsoleEnabled')
    } finally {
      await app.close()
    }
  })
})
