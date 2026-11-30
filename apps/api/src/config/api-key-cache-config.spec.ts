/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

describe('API key cache configuration', () => {
  const originalValidation = process.env.API_KEY_VALIDATION_CACHE_TTL_SECONDS
  const originalUser = process.env.API_KEY_USER_CACHE_TTL_SECONDS

  afterEach(() => {
    if (originalValidation === undefined) delete process.env.API_KEY_VALIDATION_CACHE_TTL_SECONDS
    else process.env.API_KEY_VALIDATION_CACHE_TTL_SECONDS = originalValidation
    if (originalUser === undefined) delete process.env.API_KEY_USER_CACHE_TTL_SECONDS
    else process.env.API_KEY_USER_CACHE_TTL_SECONDS = originalUser
    jest.resetModules()
  })

  function ttl() {
    jest.resetModules()
    return require('./configuration').configuration.apiKey
  }

  it('defaults API key and User authentication caches to two minutes', () => {
    delete process.env.API_KEY_VALIDATION_CACHE_TTL_SECONDS
    delete process.env.API_KEY_USER_CACHE_TTL_SECONDS

    expect(ttl()).toMatchObject({ validationCacheTtlSeconds: 120, userCacheTtlSeconds: 120 })
  })

  it('retains explicit TTL overrides', () => {
    process.env.API_KEY_VALIDATION_CACHE_TTL_SECONDS = '30'
    process.env.API_KEY_USER_CACHE_TTL_SECONDS = '45'

    expect(ttl()).toMatchObject({ validationCacheTtlSeconds: 30, userCacheTtlSeconds: 45 })
  })
})
