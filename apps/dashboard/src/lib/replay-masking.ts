/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */

// rrweb omits several input types from maskAllInputs and emits raw checkbox and radio values.
// Block charts as a unit because their SVG coordinates encode measured values.
const blockSelector =
  '.xterm, [data-chart], iframe, canvas, video, input[type=file], input[type=hidden], input[type=checkbox], input[type=radio], ' +
  'input[type=submit], input[type=image], input[type=reset], input[type=button]'
const protectedSelector = `${blockSelector}, .ph-no-capture, .ph-mask, .ph-ignore-input, [contenteditable], [data-rr-is-password], input[type=password]`

// Both the initial snapshot's value attribute and subsequent input events need the same policy.
function maskField(value: string, element?: Element): string {
  if (!element?.matches('input:not([type]), input[type=text]') || element.closest(protectedSelector)) return '*'
  if (element.getAttribute('aria-invalid') === 'true') return '*'
  const field = element.getAttribute('data-replay-field')
  const mode = element.getAttribute('inputmode')
  if (mode === 'numeric' && (field === 'Disk' || field === 'duration')) {
    return /^[1-9]\d{0,3}$/.test(value) ? value : '*'
  }
  if (mode !== 'decimal' || !/^(?:0|[1-9]\d{0,3})(?:\.\d{1,10})?$/.test(value)) return '*'
  const amount = Number(value)
  if (amount < 0.125) return '*'
  if (field === 'CPU' && amount <= 16 && !/\.\d{4}/.test(value)) return value
  if (field === 'Memory' && Number.isInteger(amount * 1024)) return value
  return '*'
}

function maskAttribute(name: string, value: string, element?: Element): string {
  if (name === 'value') return maskField(value, element)
  if (/^rr_(width|height|left|top)$/.test(name) && /^-?[\d.]+px$/.test(value)) return value
  if (!element || element.closest(protectedSelector)) return '*'
  if (name === 'class') return value
  if (name === '_cssText' && element.matches('style, link[rel=stylesheet]')) return value
  if (name === 'data-state' && /^(active|inactive|open|closed|checked|unchecked|on|off)$/.test(value)) return value
  if (name === 'aria-pressed' && /^(true|false)$/.test(value)) return value
  if (element.namespaceURI === 'http://www.w3.org/2000/svg') {
    if (name === 'd' && /^[MmLlHhVvCcSsQqTtAaZzEe\d.,+\s-]+$/.test(value)) return value
    if (/^(viewBox|width|height|x|y|x1|x2|y1|y2|cx|cy|r|stroke-width)$/.test(name) && /^[\d., -]+$/.test(value))
      return value
    if ((name === 'fill' || name === 'stroke') && /^(none|currentColor)$/.test(value)) return value
  }
  return '*'
}

export const replayMasking = {
  blockSelector,
  maskAllInputs: true,
  maskInputFn: maskField,
  maskTextSelector: '*',
  maskTextFn(text: string, element?: HTMLElement) {
    if (element?.getAttribute('data-replay-label') === text && !element.closest(protectedSelector)) return text
    return '*'.repeat(text.length)
  },
  // Setting this to true disables the custom callback and erases even approved values and CSS.
  maskAllElementAttributes: false,
  maskAttributeFn: maskAttribute,
}
