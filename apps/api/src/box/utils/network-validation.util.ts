/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */
import { isIPv4 } from 'net'

export const MAX_NETWORK_ALLOW_LIST_ENTRIES = 10
export const DISABLED_OUTBOUND_RULES_ERROR = 'disabled outbound cannot include allow_net'

// Field validators handle types and rule syntax; this checks their combination.
export function hasDisabledOutboundRules(mode: unknown, allowNet: unknown): boolean {
  return mode === 'disabled' && Array.isArray(allowNet) && allowNet.length > 0
}

const IPV4_LIKE_PATTERN = /^(\d{1,3}\.){3}\d{1,3}$/
const HOSTNAME_LABEL_PATTERN = /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?$/

export function isInvalidNumericOutboundHost(rule: string): boolean {
  const match = /^((?:\*\.)?(?:[0-9]+\.){3}[0-9]+)(?:\/[0-9]+)?(?::[0-9]+)?$/.exec(rule.trim())
  return match !== null && !isIPv4(match[1])
}

/**
 * Validates network allow list entries accepted by the Box API/core contract:
 * exact IPv4, IPv4 CIDR, exact hostname, and wildcard hostname.
 * Blank entries are ignored. Throws on the first invalid entry.
 */
export function validateNetworkAllowList(allowNet: string[]): void {
  const networks = allowNet.map((net: string) => net.trim()).filter(Boolean)

  if (networks.length > MAX_NETWORK_ALLOW_LIST_ENTRIES) {
    throw new Error(`Network allow list cannot contain more than ${MAX_NETWORK_ALLOW_LIST_ENTRIES} networks`)
  }

  for (const network of networks) {
    if (!isValidNetworkAllowEntry(network)) {
      throw new Error(
        `Invalid network allow list entry: "${network}". Must be an IPv4 address, IPv4 CIDR, hostname, or wildcard hostname`,
      )
    }
  }
}

export function isValidNetworkAllowEntry(entry: string): boolean {
  const network = entry.trim()
  if (!network) {
    return false
  }

  if (isIPv4(network)) {
    return true
  }

  if (network.includes('/')) {
    const [ipAddress, prefixLength, extra] = network.split('/')
    if (extra !== undefined || !isIPv4(ipAddress) || !/^\d+$/.test(prefixLength)) {
      return false
    }

    const prefix = Number(prefixLength)
    return prefix >= 0 && prefix <= 32
  }

  if (IPV4_LIKE_PATTERN.test(network)) {
    return false
  }

  if (network.startsWith('*.')) {
    return isValidHostname(network.slice(2))
  }

  return isValidHostname(network)
}

export function normalizeOutboundRule(entry: string): string {
  const slash = entry.indexOf('/')
  if (slash === -1 || entry !== entry.trim() || !isValidNetworkAllowEntry(entry)) return entry
  return entry.slice(0, slash + 1) + Number(entry.slice(slash + 1))
}

function isValidHostname(hostname: string): boolean {
  if (hostname.length === 0 || hostname.length > 253 || hostname.includes('..')) {
    return false
  }

  return hostname.split('.').every((label) => HOSTNAME_LABEL_PATTERN.test(label))
}
