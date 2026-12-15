/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import * as crypto from 'crypto'
import { crc32 } from 'node:zlib'

/**
 * Key class segment. `live`/`test` = user dashboard keys (Stripe-style
 * environment split); `svc` = internal machine keys (runner / proxy).
 * Cosmetic — for humans, masked display, and secret scanners; never
 * consulted during authentication.
 */
export type ApiKeyClass = 'live' | 'test' | 'svc'

const BASE62 = '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz'

// The brand prefix is operator-overridable (self-host / white-label) and ends
// up in every issued key and in secret-scanner regexes, so it is validated at
// this boundary rather than trusted.
const PREFIX_RE = /^[a-z][a-z0-9]{1,15}$/

export function generateRandomString(size: number): string {
  return crypto.randomBytes(size).toString('hex')
}

function base62FromBytes(buf: Buffer): string {
  let n = BigInt('0x' + buf.toString('hex'))
  if (n === 0n) {
    return '0'
  }
  let out = ''
  while (n > 0n) {
    out = BASE62[Number(n % 62n)] + out
    n /= 62n
  }
  return out
}

function base62FromUint32(n: number): string {
  if (n === 0) {
    return '0'
  }
  let out = ''
  while (n > 0) {
    out = BASE62[n % 62] + out
    n = Math.floor(n / 62)
  }
  return out
}

/**
 * 6-char base62 CRC32 of the random body, appended to the key so secret
 * scanners can reject malformed / fabricated tokens offline without a DB
 * lookup (GitHub's token-format scheme). Purely a leak-detection aid —
 * authentication is still SHA-256 of the whole value. 62^6 > 2^32, so 6 chars
 * always hold a uint32 CRC.
 */
function checksum(body: string): string {
  const c = crc32(Buffer.from(body)) >>> 0
  return base62FromUint32(c).padStart(6, '0')
}

/**
 * Mint an opaque API key `{prefix}_{class}_{base62(256-bit)}{crc6}`
 * (e.g. `blk_live_<~43 base62><6>`). Structure aligns with
 * Stripe/GitHub/Doppler/AWS; the prefix and class carry no security — the
 * 256-bit body plus the server-side hash do.
 */
export function generateApiKeyValue(prefix: string, keyClass: ApiKeyClass): string {
  if (!PREFIX_RE.test(prefix)) {
    throw new Error(
      `Invalid API key prefix "${prefix}": must be lowercase alphanumeric, 2-16 chars, starting with a letter (check API_KEY_PREFIX)`,
    )
  }
  const body = base62FromBytes(crypto.randomBytes(32))
  return `${prefix}_${keyClass}_${body}${checksum(body)}`
}

/**
 * Hash an API key for at-rest storage / lookup.
 *
 * Uses SHA-256 (not a slow KDF like bcrypt/scrypt/argon2) deliberately:
 * API keys produced by {@link generateApiKeyValue} carry 256 bits of
 * CSPRNG entropy (`crypto.randomBytes(32)`) -- the keyspace is
 * computationally infeasible to brute-force regardless of hash speed.
 * Slow KDFs exist to defend *low-entropy human passwords*; they impose
 * latency on every auth request without adding security for random
 * high-entropy tokens. Matches the upstream implementation
 * byte-for-byte and the documented pattern used by
 * Stripe, GitHub, Doppler, and other API-key providers.
 */
export function generateApiKeyHash(value: string): string {
  return crypto.createHash('sha256').update(value).digest('hex')
}

/**
 * The Redis key under which ApiKeyStrategy caches a validated key, owner
 * included. Whatever deletes a key or changes its owner drops this entry, or
 * the old answer keeps authenticating until it expires.
 *
 * `v2` holds the wrapped `{ apiKey, user }` value. Fills write the previous
 * release's flat payload to {@link apiKeyValidationCacheKeyLegacy} in the same
 * Lua call; readers consult only this versioned name, so entries of any other
 * shape age out instead of being read with the wrong one.
 */
export function apiKeyValidationCacheKey(keyHash: string): string {
  return `api-key:validation:v2:${keyHash}`
}

/**
 * The unversioned validation key replicas on the previous release read and
 * write. Fills double-write the flat key-only payload here alongside the
 * wrapped {@link apiKeyValidationCacheKey} entry, both with the same TTL, so a
 * rolling upgrade keeps those replicas on fresh data, and invalidations delete
 * both names.
 */
export function apiKeyValidationCacheKeyLegacy(keyHash: string): string {
  return `api-key:validation:${keyHash}`
}

export function apiKeyOrganizationBlockedCacheKey(organizationId: string): string {
  return `api-key:org-blocked:${organizationId}`
}

/**
 * Tombstone a key's revocation writes before its validation entry can be
 * deleted, so a request that read the key from PostgreSQL before the delete
 * committed cannot refill the 3h validation entry afterwards: its fill lands
 * after the tombstone and the Lua guard rejects it. Keyed by hash, so a
 * recreated key (new hash) is unaffected. Deliberately unversioned: every
 * writer and the fill guard agree on this one name across release skew.
 */
export function apiKeyRevokedCacheKey(keyHash: string): string {
  return `api-key:revoked:${keyHash}`
}

/**
 * Tombstone a user's role/email change writes before the user's validation
 * entries are deleted, so a request that read one of those entries before the
 * change committed cannot refill it with the pre-change values: its fill meets
 * this marker in the Lua guard and is skipped, and the request keeps its fresh
 * database answer uncached until the marker expires. Keyed by user, so one
 * name covers every key the user owns. Deliberately unversioned: every writer
 * and the fill guard agree on this one name across release skew.
 */
export function apiKeyUserChangedCacheKey(userId: string): string {
  return `api-key:user-changed:${userId}`
}

/**
 * Fills the validation entry atomically. KEYS: [validation, organization
 * blocked, revoked, user changed?, legacy validation?]; ARGV: [payload, ttl
 * ms, legacy payload?]. The organization-blocked and revoked guards reject
 * with 0 — authentication fails; the optional user-changed guard skips with
 * 2 — the caller keeps its fresh database answer uncached while the tombstone
 * stands; otherwise the wrapped entry and, when the legacy name is passed,
 * the previous release's flat payload are written with the same TTL.
 */
export const SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE = `
if redis.call('EXISTS', KEYS[2]) == 1 then
  return 0
end
if redis.call('EXISTS', KEYS[3]) == 1 then
  return 0
end
if KEYS[4] and redis.call('EXISTS', KEYS[4]) == 1 then
  return 2
end
redis.call('SET', KEYS[1], ARGV[1], 'PX', ARGV[2])
if KEYS[5] then
  redis.call('SET', KEYS[5], ARGV[3], 'PX', ARGV[2])
end
return 1
`

/**
 * Fills the per-user entry the authentication paths read while the shared
 * validation entry is cold. KEYS: [user cache, user changed]; ARGV: [ttl
 * seconds, user payload]. The user-change tombstone's SET precedes the
 * user-cache DEL on the writer's connection, so a fill this script accepts
 * has landed before that DEL and is removed by it; a fill arriving after the
 * tombstone is skipped with 0, and the request keeps its fresh database
 * answer uncached. Guard and write share one EVAL: an EXISTS-then-SETEX pair
 * could pass the guard, then lose the race to a change committing in between
 * and republish the pre-change entry after the DEL.
 */
export const SET_API_KEY_USER_IF_NOT_USER_CHANGED = `
if redis.call('EXISTS', KEYS[2]) == 1 then
  return 0
end
redis.call('SETEX', KEYS[1], ARGV[1], ARGV[2])
return 1
`

/**
 * Drops and reseeds a moved key's validation entry atomically. KEYS:
 * [validation, organization blocked, revoked, legacy validation]; ARGV:
 * [bare payload, ttl ms, folded account's user id]. The delete and the
 * reseed must not be two round trips: a fill landing between them re-enters,
 * and the reseed that follows either clobbers a fresh wrapped entry the fill
 * just upgraded to, or — for a stale fill still carrying the folded account's
 * owner — lands on an entry the next request then trusts. One EVAL makes the
 * drop and the reseed atomic, and the owner fence decides between the two
 * fills: an entry still owned by the folded account (the pre-move cache, or a
 * stale fill that resolved the key from PostgreSQL before the move committed)
 * is replaced, while an entry owned by the new account is a fresh resolve and
 * outranks the reseed — the bare entry would only cost it another owner
 * lookup. Guarded by the same organization-blocked and revocation tombstones
 * the fill guard checks, and a blocked or revoked key's entry is dropped
 * rather than reseeded. The unversioned legacy entry goes in the same EVAL:
 * replicas on the previous release read that name, and the moved key must
 * stop resolving to the folded account there too — they re-resolve the owner
 * fresh from PostgreSQL, whose row now carries the new account. Returns 1
 * when the bare entry landed, 0 when a tombstone dropped the entry instead,
 * and 2 when the fence kept a fresh entry in place.
 */
export const RESEED_MOVED_KEY_VALIDATION = `
if redis.call('EXISTS', KEYS[2]) == 1 or redis.call('EXISTS', KEYS[3]) == 1 then
  redis.call('DEL', KEYS[1], KEYS[4])
  return 0
end
redis.call('DEL', KEYS[4])
local existing = redis.call('GET', KEYS[1])
if existing then
  local ok, parsed = pcall(cjson.decode, existing)
  if ok and type(parsed) == 'table' then
    local owner = type(parsed.user) == 'table' and parsed.user.userId or parsed.userId
    if owner ~= nil and owner ~= ARGV[3] then
      return 2
    end
  end
end
redis.call('SET', KEYS[1], ARGV[1], 'PX', ARGV[2])
return 1
`

/**
 * Non-secret prefix used for masked display (`blk_live_••••abc`). Returns the
 * `{prefix}_{class}_` head for current keys; for legacy single-segment values
 * (`dtn_…`) falls back to the first 3 characters, matching the
 * pre-existing stored `keyPrefix` so already-issued rows render unchanged.
 */
export function extractKeyDisplayPrefix(value: string): string {
  const firstUnderscore = value.indexOf('_')
  if (firstUnderscore === -1) {
    return value.substring(0, 3)
  }
  const secondUnderscore = value.indexOf('_', firstUnderscore + 1)
  if (secondUnderscore === -1) {
    return value.substring(0, 3)
  }
  return value.substring(0, secondUnderscore + 1)
}
