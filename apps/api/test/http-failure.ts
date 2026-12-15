/* Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0 */

import { jest } from '@jest/globals'
import { ArgumentsHost } from '@nestjs/common'
import { AllExceptionsFilter } from '../src/filters/all-exceptions.filter'

export function httpFailureFixture(path = '/api/v1/org/boxes', challenge?: string) {
  const json = jest.fn<(body: { code: string }) => void>()
  const status = jest.fn<(status: number) => { json: typeof json }>().mockReturnValue({ json })
  const setHeader = jest.fn()
  const sendFile = jest.fn()
  const incrementFailedAuth = jest.fn<() => Promise<void>>()
  const filter = new AllExceptionsFilter({ incrementFailedAuth } as never)
  const host = {
    switchToHttp: () => ({
      getRequest: () => ({ path, url: path }),
      getResponse: () => ({
        status,
        setHeader,
        sendFile,
        getHeader: () => undefined,
        hasHeader: (name: string) => name === 'WWW-Authenticate' && !!challenge,
      }),
    }),
  } as ArgumentsHost
  return { filter, host, json, status, setHeader, sendFile, incrementFailedAuth }
}
