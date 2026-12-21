/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { failureCodeOf, sanitizeBoxError } from './sanitize-error.util'

describe('sanitizeBoxError', () => {
  const PROXY = 'registry-proxy-abc.a.run.app'
  const ORG = '0aaa0000-0000-4000-8000-000000000001'

  // The shape the runtime reports a pull through the registry proxy failing
  // in: the ref it was handed, and the request URL its registry client adds.
  const failedPull = (proxied: string, url: string) =>
    `Failed to pull image '${proxied}' after trying 1 registry:\n` +
    `  - ${proxied}: failed to pull manifest [DENIED]: Registry error: url ${url}, ` +
    `envelope: upstream ghcr.io refused the organization's registry credential`

  afterEach(() => {
    delete process.env.REGISTRY_PROXY_HOST
  })

  // The tenant named ghcr.io/acme/app:1 and reads that back as the box's
  // image; the reason its box failed has to name the same image, not the
  // proxy's address and the organization segment the resolver put in front.
  it('names the upstream image in a failed private pull, not the registry proxy', () => {
    process.env.REGISTRY_PROXY_HOST = PROXY

    const { errorReason } = sanitizeBoxError(
      failedPull(`${PROXY}/${ORG}/ghcr.io/acme/app:1`, `https://${PROXY}/v2/${ORG}/ghcr.io/acme/app/manifests/1`),
    )

    expect(errorReason).toBe(failedPull('ghcr.io/acme/app:1', 'https://ghcr.io/v2/acme/app/manifests/1'))
  })

  // Before any manifest, the registry client asks the proxy's /v2/ for its
  // authentication challenge, and an unreachable proxy fails that request by
  // its URL. That URL names no image, and the fault is the proxy's rather than
  // ghcr.io's, so it reads as the proxy without its address.
  it('names an unreachable registry proxy without its address', () => {
    process.env.REGISTRY_PROXY_HOST = PROXY
    const unreachable = (proxied: string, url: string) =>
      `Failed to pull image '${proxied}' after trying 1 registry:\n` +
      `  - ${proxied}: failed to pull a registry token: error sending request for url (${url})`

    const { errorReason } = sanitizeBoxError(unreachable(`${PROXY}/${ORG}/ghcr.io/acme/app:1`, `https://${PROXY}/v2/`))

    expect(errorReason).toBe(unreachable('ghcr.io/acme/app:1', 'the registry proxy'))
  })

  // A runner wraps a reason it thinks recoverable in JSON; the reason inside
  // reaches the tenant just the same.
  it('names the upstream image inside a recoverable error too', () => {
    process.env.REGISTRY_PROXY_HOST = PROXY

    const reported = JSON.stringify({
      recoverable: true,
      errorReason: `pulling ${PROXY}/${ORG}/docker.io/library/alpine:3.20: no space left on device`,
    })

    expect(sanitizeBoxError(reported)).toEqual({
      recoverable: true,
      errorReason: 'pulling docker.io/library/alpine:3.20: no space left on device',
      runnerReported: true,
    })
  })

  it.each([true, false])('preserves recoverable=%s in object and JSON runner reports', (recoverable) => {
    const report = { recoverable, errorReason: 'disk full' }
    const expected = { ...report, runnerReported: true }
    expect(sanitizeBoxError(report)).toEqual(expected)
    expect(sanitizeBoxError(JSON.stringify(report))).toEqual(expected)
  })

  it.each([
    '{"error":"bad gateway"}',
    '{"recoverable":true}',
    { recoverable: 'yes', errorReason: 'disk full' },
    { recoverable: true },
    null,
  ])('does not attribute %j to the runner', (error) => {
    expect(sanitizeBoxError(error)).toEqual({ recoverable: false, runnerReported: false, errorReason: String(error) })
  })

  it.each(['VOLUME_SUBPATH_NOT_FOUND', 'VOLUME_SUBPATH_INVALID'])(
    'retains only the Filestore diagnostic %s',
    (code) => {
      const prefix = 'FILESTORE_VOLUME_PREPARE_FAILED: failed to prepare filestore volume v on instance i for box b'
      expect(sanitizeBoxError(new Error(`${prefix}: ${code}: /mnt/private on 10.0.0.1:/vol`)).errorReason).toBe(
        `${prefix}: ${code}`,
      )
    },
  )

  it.each(['VOLUME_SUBPATH_UNSUPPORTED: /mnt/private', 'mount failed: VOLUME_SUBPATH_INVALID: /mnt/private'])(
    'does not promote an unrecognized or nested diagnostic: %s',
    (detail) => {
      const prefix = 'FILESTORE_VOLUME_PREPARE_FAILED: failed to prepare filestore volume v on instance i for box b'
      expect(sanitizeBoxError(new Error(`${prefix}: ${detail}`)).errorReason).toBe(prefix)
    },
  )

  it('keeps Filestore mount targets out of public error reasons', () => {
    const failure =
      'FILESTORE_VOLUME_PREPARE_FAILED: failed to prepare filestore volume volume-1 on instance ml-scratch for box box-1: ' +
      'filestore ml-scratch mount target mismatch at /mnt/boxlite-filestore-ml-scratch: ' +
      'mounted source "10.0.0.7:/vol1", requested source "10.0.0.9:/vol2"'

    const { errorReason } = sanitizeBoxError(new Error(failure))

    expect(errorReason).toBe(
      'FILESTORE_VOLUME_PREPARE_FAILED: failed to prepare filestore volume volume-1 on instance ml-scratch for box box-1',
    )
    expect(errorReason).not.toContain('10.0.0.7')
    expect(errorReason).not.toContain('10.0.0.9')
    expect(errorReason).not.toContain('/vol1')
    expect(errorReason).not.toContain('/vol2')
    expect(errorReason).not.toContain('/mnt/')
  })

  it('leaves a reason that names no registry proxy as it was', () => {
    process.env.REGISTRY_PROXY_HOST = PROXY
    const direct = failedPull('quay.io/acme/app:1', 'https://quay.io/v2/acme/app/manifests/1')

    expect(sanitizeBoxError(new Error(direct)).errorReason).toBe(direct)
  })
})

describe('Runner failure metadata', () => {
  it('keeps a code-only error eligible for late completion without trusting attribution flags', () => {
    expect(sanitizeBoxError('{"errorReason":"failed","code":"engine_unavailable","runnerReported":true}')).toEqual({
      errorReason: 'failed',
      code: 'engine_unavailable',
      recoverable: false,
      runnerReported: false,
    })
  })

  it('prefers the reported cause over inferred disk or image failures', () => {
    const failure = sanitizeBoxError('{"errorReason":"failed","recoverable":true,"code":"engine_unavailable"}')
    expect(failureCodeOf(failure, true)).toBe('engine_unavailable')
  })

  it('ignores a non-text code and refuses a Runner override of failure attribution', () => {
    expect(sanitizeBoxError('{"errorReason":"failed","recoverable":false,"code":500}').code).toBeUndefined()
    expect(
      sanitizeBoxError(
        '{"errorReason":"Job timed out","recoverable":false,"code":"engine_unavailable","runnerReported":false}',
      ),
    ).toMatchObject({ code: 'engine_unavailable', recoverable: false, runnerReported: true })
  })
})
