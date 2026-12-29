// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { isIP } from 'node:net'
import { isInternal } from './public-address'

const internal = (address: string) => isInternal({ address, family: isIP(address) })

describe('whether an address is internal', () => {
  it.each(['8.8.8.8', '93.184.216.34', '172.32.0.1', '223.255.255.255', '2606:4700::1111', '::ffff:8.8.8.8'])(
    'lets %s through',
    (address) => expect(internal(address)).toBe(false),
  )
  it.each([
    ...['0.0.0.0', '10.0.0.5', '100.64.0.1', '127.0.0.1', '169.254.169.254', '172.16.0.1', '192.168.1.1', '198.18.0.1'],
    ...['255.255.255.255', '::', '::1', '::127.0.0.1', '::ffff:10.0.0.1', '::ffff:169.254.169.254', '64:ff9b::a00:1'],
    ...['2002:a00:1::', 'fd00::1', 'fe80::1', 'ff02::1'],
  ])('holds %s back', (address) => expect(internal(address)).toBe(true))
})
