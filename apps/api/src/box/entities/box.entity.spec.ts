/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { getMetadataArgsStorage } from 'typeorm'
import { BOX_ID_LENGTH, BOX_ID_REGEX } from '../utils/box-id.util'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { Box } from './box.entity'

describe('Box entity schema contract', () => {
  it('declares the admission check and cleanup index its migration creates', () => {
    // Schema generation drops database checks and indexes that no entity
    // declares, so both objects of the admission migration belong here.
    const storage = getMetadataArgsStorage()
    const index = storage.indices.find(
      (candidate) => candidate.target === Box && candidate.name === 'box_creation_admission_cleanup_idx',
    )
    const check = storage.checks.find(
      (candidate) => candidate.target === Box && candidate.name === 'box_creation_admission_check',
    )

    expect(index?.synchronize).toBe(false)
    expect(check?.expression).toContain(`"creationAdmission" IN ('pending', 'admitted', 'rejected')`)
  })
})

describe('Box entity public identity', () => {
  it('mints a single 12-character public id as the primary identity', () => {
    const box = new Box('us', 'data-loader')

    expect(box.id).toHaveLength(BOX_ID_LENGTH)
    expect(box.id).toMatch(BOX_ID_REGEX)
    expect((box as any).boxId).toBeUndefined()
    expect(box.name).toBe('data-loader')
  })
})

describe('Box entity destroy invariant', () => {
  it('keeps an errored box pending while a destroy intent is being reconciled', () => {
    const box = new Box('us', 'errored-box')
    box.state = BoxState.ERROR
    box.desiredState = BoxDesiredState.DESTROYED
    box.pending = true

    box.enforceInvariants()

    expect(box.pending).toBe(true)
  })
})

describe('Box entity secret redaction', () => {
  it('omits the secrets field from JSON.stringify output', () => {
    const box = new Box('us', 'secret-box')
    box.secrets = [
      {
        name: 'openai',
        value: 'sk-super-secret',
        hosts: ['api.openai.com'],
        headers: { Authorization: 'Bearer {value}' },
      },
    ]

    const serialized = JSON.stringify(box)

    expect(serialized).not.toContain('sk-super-secret')
    expect(JSON.parse(serialized)).not.toHaveProperty('secrets')
  })

  it('keeps the secrets field absent when empty', () => {
    const box = new Box('us', 'no-secrets')

    // Check the field directly: a substring scan would false-positive on a
    // name like "no-secrets".
    expect(JSON.parse(JSON.stringify(box))).not.toHaveProperty('secrets')
  })
})
