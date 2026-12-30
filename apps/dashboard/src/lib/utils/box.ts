/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Box, BoxDesiredState, BoxState, type NetworkInfo, NetworkMode } from '@boxlite-ai/api-client'
import { getBoxDisplayName, getBoxPublicId } from '../box-identity'

export function outboundPolicyState(policy?: NetworkInfo['outbound']) {
  if (policy?.mode === NetworkMode.DISABLED) return 'disabled'
  if (policy?.mode !== NetworkMode.ENABLED) return 'unknown'
  return policy.allow_net.length || policy.deny_net?.length ? 'restricted' : 'empty'
}

export function isStartable(box: Box): boolean {
  return box.state === BoxState.STOPPED
}

export function isStoppable(box: Box): boolean {
  return box.state === BoxState.STARTED
}

export function isRecoverable(box: Box): boolean {
  return box.state === BoxState.ERROR && box.recoverable === true
}

export function isTransitioning(box: Box): boolean {
  return (
    box.state === BoxState.CREATING ||
    box.state === BoxState.STARTING ||
    box.state === BoxState.STOPPING ||
    box.state === BoxState.DESTROYING ||
    box.state === BoxState.RESTORING
  )
}

export function getBoxDisplayLabel(box: Box): string {
  const displayName = getBoxDisplayName(box)
  const publicId = getBoxPublicId(box)
  return publicId ? `${displayName} (${publicId})` : displayName
}

export type BoxBulkAction = 'Start' | 'Stop' | 'Delete'

/** A state change can be requested before the next lifecycle event reaches the list. */
export function supportsBulkAction(box: Box, action: BoxBulkAction): boolean {
  if (
    !box.id ||
    box.desiredState === BoxDesiredState.DESTROYED ||
    (box.desiredState && (isStartable(box) || isStoppable(box)) && box.desiredState !== box.state)
  )
    return false

  if (action === 'Start') return isStartable(box)
  if (action === 'Stop') return isStoppable(box)
  return (
    !isTransitioning(box) &&
    box.state !== BoxState.DESTROYED &&
    box.state !== BoxState.ARCHIVING &&
    box.state !== BoxState.RESIZING
  )
}
