/** The visitor-facing host on the Box tunnel hop: only a proof signed with the proxy API key is kept, so a direct client cannot choose it. */
import { createHmac } from 'node:crypto'

export const PUBLIC_HOST_HEADER = 'x-boxlite-public-host'

/** `<expiry>.<hmac>.<host>`; the proxy verifies the HMAC and keeps the host for 60 s. */
export function publicHostProof(host: string, proxyApiKey: string | undefined, now = Date.now()): string | undefined {
  if (!proxyApiKey) return undefined
  const expiry = String(Math.floor(now / 1000) + 60)
  const normalized = host.toLowerCase()
  const mac = createHmac('sha256', proxyApiKey).update(`boxlite-public-host-v1\n${expiry}\n${normalized}`).digest('hex')
  return `${expiry}.${mac}.${normalized}`
}
