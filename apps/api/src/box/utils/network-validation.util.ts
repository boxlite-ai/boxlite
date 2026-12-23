/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */
import { isIPv4, isIPv6 } from 'net'

export const MAX_NETWORK_ALLOW_LIST_ENTRIES = 10
const MAX_EXTENDED_RULES = 64
export const DISABLED_OUTBOUND_RULES_ERROR = 'disabled outbound cannot include allow_net'

// Field validators handle types and rule syntax; this checks their combination.
export function hasDisabledOutboundRules(mode: unknown, allowNet: unknown): boolean {
  return mode === 'disabled' && Array.isArray(allowNet) && allowNet.length > 0
}

const IPV4_LIKE_PATTERN = /^(\d+\.){3}\d+$/
const HOSTNAME_LABEL_PATTERN = /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?$/

/**
 * Validates network allow list entries accepted by the Box API/core contract:
 * IPs, CIDRs, exact and wildcard names with optional destination ports.
 * Count before normalizing so repeated entries cannot evade the limit.
 */
export function validateNetworkAllowList(allowNet: string[]): void {
  if (allowNet.length > MAX_EXTENDED_RULES) {
    throw new Error(`Network allow list cannot contain more than ${MAX_EXTENDED_RULES} networks`)
  }

  for (const network of allowNet) {
    if (!isValidOutboundRule(network)) {
      throw new Error(
        `Invalid network allow list entry: "${network}". Expected an IP, CIDR or hostname with an optional port`,
      )
    }
  }
}

// The public DTO accepts only hostnames and IPv4 rules.
export function isValidNetworkAllowEntry(entry: string): boolean {
  return !entry.includes(':') && isValidOutboundRule(entry)
}

function isValidOutboundRule(entry: string): boolean {
  const network = entry.trim()
  if (validAddress(network)) return true
  const split = network.lastIndexOf(':')
  if (split < 0) return isValidHostname(network)
  const port = network.slice(split + 1)
  if (!/^\d+$/.test(port) || Number(port) < 1 || Number(port) > 65535) return false
  const host = network.slice(0, split)
  if (host.startsWith('[') && host.endsWith(']')) {
    return host.includes(':') && validAddress(host.slice(1, -1))
  }
  return !host.includes(':') && (validAddress(host) || isValidHostname(host))
}

// Inputs have passed the address/name/port grammar. Parse the host before
// deciding whether a rule needs a native link. Mapped addresses use IPv4.
export function nativeIPv6Rule(rule: string): boolean {
  const value = rule.trim()
  const host = value.startsWith('[') ? value.slice(1, value.indexOf(']')) : value
  const [ip] = host.split('/')
  return isIPv6(ip) && !ip.includes('%') && !mappedIPv4(ip)
}

function mappedIPv4(ip: string): boolean {
  return /^\[::ffff:[\da-f]+:[\da-f]+\]$/.test(new URL(`http://[${ip}]/`).hostname)
}

function validAddress(value: string): boolean {
  const [ip, bits, extra] = value.split('/')
  if (extra !== undefined || (bits !== undefined && !/^\d+$/.test(bits))) return false
  if (isIPv4(ip)) return bits === undefined || Number(bits) <= 32
  if (ip.includes('%') || !isIPv6(ip)) return false
  if (bits === undefined) return true
  // Normalize expanded and dotted IPv4-mapped addresses before checking their prefix.
  return Number(bits) <= 128 && (!mappedIPv4(ip) || Number(bits) >= 96)
}

function isValidHostname(hostname: string): boolean {
  if (hostname.startsWith('*.')) hostname = hostname.slice(2)
  if (IPV4_LIKE_PATTERN.test(hostname)) return false
  if (hostname.length === 0 || hostname.length > 253 || hostname.includes('..')) {
    return false
  }

  return hostname.split('.').every((label) => HOSTNAME_LABEL_PATTERN.test(label))
}
