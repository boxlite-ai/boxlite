/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import boxliteIconOnLight from './boxlite-icon-on-light.svg'
import boxliteIconOnDark from './boxlite-icon-on-dark.svg'
import boxliteLogoOnLight from './boxlite-on-light.svg'
import boxliteLogoOnDark from './boxlite-on-dark.svg'
import wordmarkOnLight from './boxlite-word-on-light.svg'
import wordmarkOnDark from './boxlite-word-on-dark.svg'

type LogoProps = {
  className?: string
  decorative?: boolean
}

type LogoTextProps = {
  className?: string
}

export function Logo({ className = 'h-7 w-7', decorative = false }: LogoProps) {
  const imageProps = decorative ? { alt: '', 'aria-hidden': true } : { alt: 'BoxLite' }

  return (
    <span className="inline-flex items-center justify-center">
      <img {...imageProps} src={boxliteIconOnLight} className={`block ${className} object-contain dark:hidden`} />
      <img {...imageProps} src={boxliteIconOnDark} className={`hidden ${className} object-contain dark:block`} />
    </span>
  )
}

export function LogoText({ className = 'h-9 w-auto' }: LogoTextProps = {}) {
  const imageClassName = `${className} object-contain`

  return (
    <span className="inline-flex items-center text-foreground">
      <img src={boxliteLogoOnLight} alt="BoxLite" className={`block dark:hidden ${imageClassName}`} />
      <img src={boxliteLogoOnDark} alt="BoxLite" className={`hidden dark:block ${imageClassName}`} />
    </span>
  )
}

/** The public frame and signed-in navigation reserve the same space for the wordmark. */
export function ConsoleBrand() {
  return (
    <span className="console-brand">
      <Logo decorative className="size-full" />
      <img src={wordmarkOnLight} alt="BoxLite" className="h-4 w-auto dark:hidden" />
      <img src={wordmarkOnDark} alt="BoxLite" className="hidden h-4 w-auto dark:block" />
    </span>
  )
}
