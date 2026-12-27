// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import type { LookupAddress } from 'node:dns'
import { lookup } from 'node:dns/promises'
import { BlockList, isIP } from 'node:net'

/** Loopback, private, link-local, CGNAT, multicast and reserved ranges: never a server that a person may name. */
const INTERNAL = new BlockList()
for (const [net, bits] of [
  ['0.0.0.0', 8],
  ['10.0.0.0', 8],
  ['100.64.0.0', 10],
  ['127.0.0.0', 8],
  ['169.254.0.0', 16],
  ['172.16.0.0', 12],
  ['192.0.0.0', 24],
  ['192.168.0.0', 16],
  ['198.18.0.0', 15],
  ['224.0.0.0', 3],
] as const) {
  INTERNAL.addSubnet(net, bits, 'ipv4')
}
// ::/96 also holds IPv4-compatible forms (::127.0.0.1); NAT64 and 6to4 can reach IPv4 inside.
// ::ffff:0:0/96 must not be here: Node holds every IPv4 address against it, and checks those forms by the rules above.
for (const [net, bits] of [
  ['::', 96],
  ['64:ff9b::', 96],
  ['64:ff9b:1::', 48],
  ['2002::', 16],
  ['fc00::', 7],
  ['fe80::', 10],
  ['ff00::', 8],
] as const)
  INTERNAL.addSubnet(net, bits, 'ipv6')

/** Every address of a host. Connect to one of these, so that DNS cannot change between the check and the use. */
export const addressesOf = async (host: string): Promise<LookupAddress[]> =>
  isIP(host) ? [{ address: host, family: isIP(host) }] : lookup(host, { all: true })

export const isInternal = ({ address, family }: LookupAddress): boolean =>
  INTERNAL.check(address, family === 6 ? 'ipv6' : 'ipv4')
