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

  // A gateway's error body parses as JSON but is nobody's runner report: the
  // recovery markers must keep it on the control plane's side of the line, or
  // the completion cold path would read it as the runner's own failure.
  it('treats JSON without the runner shape as control-plane words', () => {
    expect(sanitizeBoxError('{"error":"bad gateway"}')).toEqual({
      recoverable: false,
      errorReason: '{"error":"bad gateway"}',
      runnerReported: false,
    })
  })

  it('marks a report runner-reported only when both marker fields carry their types', () => {
    expect(sanitizeBoxError(JSON.stringify({ recoverable: true, errorReason: 'disk full' }))).toEqual({
      recoverable: true,
      errorReason: 'disk full',
      runnerReported: true,
    })
    expect(sanitizeBoxError(JSON.stringify({ recoverable: false, errorReason: 'denied' }))).toEqual({
      recoverable: false,
      errorReason: 'denied',
      runnerReported: true,
    })
    // Half a report is not a report.
    expect(sanitizeBoxError('{"recoverable":true}')).toEqual({
      recoverable: false,
      errorReason: '{"recoverable":true}',
      runnerReported: false,
    })
  })

  // The report also travels as an object in process, and its marker fields
  // must carry their types there too: nobody typed the shape a transport
  // invented, and wrong-typed markers are control-plane words like any other.
  it('marks an object report runner-reported only when its fields carry their types', () => {
    expect(sanitizeBoxError({ recoverable: true, errorReason: 'disk full' })).toEqual({
      recoverable: true,
      errorReason: 'disk full',
      runnerReported: true,
    })
    expect(sanitizeBoxError({ recoverable: 'yes', errorReason: 'disk full' })).toEqual({
      recoverable: false,
      errorReason: '[object Object]',
      runnerReported: false,
    })
    expect(sanitizeBoxError({ recoverable: true })).toEqual({
      recoverable: false,
      errorReason: '[object Object]',
      runnerReported: false,
    })
  })

  it('handles a null error as control-plane words', () => {
    expect(sanitizeBoxError(null)).toEqual({ recoverable: false, errorReason: 'null', runnerReported: false })
  })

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

// A runner that knows who can fix a failure names its code. One that only
// knows the caller can recover leaves the code to be deduced.
describe('failureCodeOf', () => {
  it('believes the code a runner reports', () => {
    expect(
      sanitizeBoxError(
        '{"errorReason":"start box: context deadline exceeded","recoverable":false,"code":"engine_unavailable"}',
      ).code,
    ).toBe('engine_unavailable')
  })

  it.each([
    [{ recoverable: true }, 'resource_exhausted'],
    [{ recoverable: false }, undefined],
    [{ code: 'engine_unavailable', recoverable: true }, 'engine_unavailable'],
    [{ recoverable: false }, 'image_pull_failed', true],
  ])('deduces the cause from what is known: %j', (failure, code, imagePullFailed = false) => {
    expect(failureCodeOf(failure, imagePullFailed)).toBe(code)
  })

  it('ignores a code that is not text', () => {
    expect(sanitizeBoxError('{"errorReason":"failed","recoverable":false,"code":500}').code).toBeUndefined()
  })
})
