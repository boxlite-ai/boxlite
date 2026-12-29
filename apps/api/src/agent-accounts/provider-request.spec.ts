// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { lookup } from 'node:dns/promises'
import * as https from 'node:https'
import { type AddressInfo, createServer } from 'node:net'
import * as addresses from '../common/utils/public-address'
import { sendToProvider } from './provider-request'

jest.mock('node:dns/promises', () => ({ ...jest.requireActual('node:dns/promises'), lookup: jest.fn() }))
jest.mock('node:https', () => {
  const real = jest.requireActual('node:https')
  return { ...real, request: jest.fn(real.request) }
})

const resolve = jest.mocked(lookup) as unknown as jest.Mock
const send = (url: string, signal = AbortSignal.timeout(5000)) =>
  sendToProvider({ url, guarded: true, method: 'GET', headers: {}, signal })

describe('a request to an address that a person chose', () => {
  beforeEach(() => {
    jest.mocked(https.request).mockClear()
    resolve.mockReset()
  })
  afterEach(() => jest.restoreAllMocks())

  it.each([
    ['a private address', 'https://models.example.com/v1', ['10.0.0.5']],
    ['the metadata server', 'https://models.example.com/v1', ['169.254.169.254']],
    ['a private address among public ones', 'https://models.example.com/v1', ['93.184.216.34', '192.168.1.1']],
    ['a private IPv6 address', 'https://models.example.com/v1', ['fd00::1']],
    ['IPv4 written as IPv6', 'https://[::ffff:10.0.0.1]/v1', []],
    ['this computer', 'https://127.0.0.1/v1', []],
    ['this computer written as a number', 'https://2130706433/v1', []],
    ['this computer in IPv6', 'https://[::1]/v1', []],
    ['a server without HTTPS', 'http://models.example.com/v1', ['93.184.216.34']],
  ])('is not sent to %s', async (_, url, found) => {
    resolve.mockResolvedValue(found.map((address) => ({ address, family: address.includes(':') ? 6 : 4 })))
    await expect(send(url)).rejects.toMatchObject({
      status: 400,
      message: 'This address is not a public HTTPS server.',
    })
    expect(https.request).not.toHaveBeenCalled()
  })

  it('says so when the name does not exist', async () => {
    resolve.mockRejectedValue(new Error('ENOTFOUND'))
    await expect(send('https://nowhere.example/v1')).rejects.toMatchObject({ status: 502 })
    expect(https.request).not.toHaveBeenCalled()
  })

  it.each([
    ['is given up while the name is looked up', 20],
    ['was given up already', 0],
  ])('ends when it %s', async (_, wait) => {
    resolve.mockReturnValue(new Promise(() => undefined))
    const caller = new AbortController()
    if (wait) setTimeout(() => caller.abort(), wait)
    else caller.abort()
    const ended = send('https://slow.example/v1', caller.signal).catch((error) => error.status)
    expect(await Promise.race([ended, new Promise((late) => setTimeout(late, 1000, 'still waiting'))])).toBe(502)
    expect(https.request).not.toHaveBeenCalled()
  })

  it('connects to the address it checked, whatever the name leads to a moment later', async () => {
    let hello = ''
    const server = createServer((socket) =>
      socket.once('data', (data) => socket.destroy(void (hello += data.toString('latin1')))),
    )
    await new Promise<void>((done) => server.listen(0, '127.0.0.1', done))
    try {
      // The one on localhost passes for a public server here.
      jest.spyOn(addresses, 'isInternal').mockReturnValue(false)
      resolve
        .mockResolvedValueOnce([{ address: '127.0.0.1', family: 4 }])
        .mockResolvedValue([{ address: '10.0.0.5', family: 4 }])
      const { port } = server.address() as AddressInfo
      await expect(send(`https://models.example.com:${port}/v1`)).rejects.toMatchObject({ status: 502 })
      expect(resolve).toHaveBeenCalledTimes(1)
      // The certificate is still checked against the name.
      expect(hello).toContain('models.example.com')
    } finally {
      server.close()
    }
  })
})
