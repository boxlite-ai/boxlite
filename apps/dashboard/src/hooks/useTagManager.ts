/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { useEffect } from 'react'
import { useLocation } from 'react-router-dom'
import { templateUrl } from '@/lib/console-recording'
import { useConfig } from './useConfig'

type ConsentState = 'granted' | 'denied'
type ConsentTypes = Record<
  | 'ad_personalization'
  | 'ad_storage'
  | 'ad_user_data'
  | 'analytics_storage'
  | 'functionality_storage'
  | 'personalization_storage'
  | 'security_storage',
  ConsentState
>

declare global {
  interface Window {
    dataLayer?: unknown[]
  }
  interface Navigator {
    /** The Global Privacy Control signal; absent in browsers that do not send it. */
    globalPrivacyControl?: boolean
  }
}

const containerId = /^GTM-[A-Z0-9]+$/
const allDenied: ConsentTypes = {
  ad_personalization: 'denied',
  ad_storage: 'denied',
  ad_user_data: 'denied',
  analytics_storage: 'denied',
  functionality_storage: 'denied',
  personalization_storage: 'denied',
  security_storage: 'granted',
}
const allGranted = grant(allDenied)
/** Regions where every Google consent type starts denied: the EEA, UK, Switzerland, Brazil and Crown dependencies. */
export const consentRegions = [
  'AT',
  'BE',
  'BG',
  'BR',
  'CH',
  'CY',
  'CZ',
  'DE',
  'DK',
  'EE',
  'ES',
  'FI',
  'FR',
  'GB',
  'GG',
  'GR',
  'HR',
  'HU',
  'IE',
  'IM',
  'IS',
  'IT',
  'JE',
  'LI',
  'LT',
  'LU',
  'LV',
  'MT',
  'NL',
  'NO',
  'PL',
  'PT',
  'RO',
  'SE',
  'SI',
  'SK',
]

function grant(types: ConsentTypes): ConsentTypes {
  return Object.fromEntries(Object.keys(types).map((type) => [type, 'granted'])) as ConsentTypes
}

// Google tags read consent commands only as `arguments` objects, not arrays.
function gtag(..._command: unknown[]) {
  // eslint-disable-next-line prefer-rest-params
  ;(window.dataLayer ??= []).push(arguments)
}

/**
 * Pushes the Consent Mode defaults before any Google tag loads. GPC denies everything; otherwise
 * consent regions start denied, Canada allows analytics only and every other region is granted.
 */
export function pushConsentDefaults(globalPrivacyControl: boolean) {
  const wait = { wait_for_update: 500 }
  if (globalPrivacyControl) {
    gtag('consent', 'default', { ...allDenied, ...wait })
  } else {
    gtag('consent', 'default', { ...allDenied, region: consentRegions, ...wait })
    gtag('consent', 'default', {
      ...allDenied,
      analytics_storage: 'granted',
      functionality_storage: 'granted',
      personalization_storage: 'granted',
      region: ['CA'],
      ...wait,
    })
    gtag('consent', 'default', { ...allGranted, ...wait })
  }
  gtag('set', 'ads_data_redaction', true)
  gtag('set', 'url_passthrough', false)
}

let loaded = false
const campaignParameter = /^utm_(source|medium|campaign|term|content)$/

/** The page URL Google receives: the Console route template plus campaign parameters only. */
export function sanitizedPage(href: string): string {
  const { searchParams } = new URL(href)
  const campaign = new URLSearchParams([...searchParams].filter(([key]) => campaignParameter.test(key))).toString()
  return templateUrl(href) + (campaign ? '?' + campaign : '')
}

function referrerOrigin(): string {
  try {
    return new URL(document.referrer).origin
  } catch {
    return ''
  }
}

/**
 * Loads the configured Tag Manager container while `usage` holds. A later decline denies every
 * consent type; turning usage back on takes effect on the next page load.
 */
export function useTagManager(usage: boolean | undefined) {
  const { googleTagManagerId } = useConfig()
  const { pathname, search } = useLocation()
  const page = sanitizedPage(window.location.origin + pathname + search)
  useEffect(() => {
    if (!googleTagManagerId || !containerId.test(googleTagManagerId) || usage === undefined) return
    if (!usage) {
      if (loaded) gtag('consent', 'update', allDenied)
      return
    }
    if (loaded) return
    loaded = true
    pushConsentDefaults(navigator.globalPrivacyControl === true)
    // Google tags otherwise read the raw URL, which can carry resource IDs and tokens.
    gtag('set', { page_location: page, page_referrer: referrerOrigin() })
    ;(window.dataLayer ??= []).push({ 'gtm.start': Date.now(), event: 'gtm.js' })
    const script = document.createElement('script')
    script.async = true
    script.src = `https://www.googletagmanager.com/gtm.js?id=${googleTagManagerId}`
    document.head.appendChild(script)
    // eslint-disable-next-line react-hooks/exhaustive-deps -- the page effect below reports later pages
  }, [googleTagManagerId, usage])

  useEffect(() => {
    if (!loaded || !usage) return
    gtag('set', { page_location: page })
    window.dataLayer?.push({ event: 'console_page_view', page_location: page })
  }, [page, usage])
}
