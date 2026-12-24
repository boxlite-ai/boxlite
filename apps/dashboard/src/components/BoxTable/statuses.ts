/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { ListBoxesPaginatedStatesEnum as State } from '@boxlite-ai/api-client'

export const statuses = [
  { label: 'Running', states: [State.STARTED], color: 'success' },
  { label: 'Stopped', states: [State.STOPPED], color: 'muted-foreground' },
  { label: 'Error', states: [State.ERROR], color: 'destructive' },
  { label: 'Starting', states: [State.CREATING, State.STARTING, State.RESTORING], color: 'warning' },
  { label: 'Stopping', states: [State.STOPPING], color: 'warning' },
  { label: 'Resizing', states: [State.RESIZING], color: 'warning' },
  { label: 'Deleting', states: [State.DESTROYING], color: 'warning' },
]
