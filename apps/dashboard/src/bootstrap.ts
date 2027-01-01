/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import './index.css'
import './components/BoxTable/boxes.css'
import { captureCiCallback } from './lib/ci-connect'

captureCiCallback()
void import('./entry').then(({ ready }) => ready).catch(() => window.dispatchEvent(new Event('boxlite:startup-error')))
