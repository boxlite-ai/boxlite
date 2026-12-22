/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
// The API sets this marker before serving the page. Missing or stale clients still face the API checks.
export const consoleCaptureEnabled = () => document.documentElement.dataset.consoleCapture === 'true'
