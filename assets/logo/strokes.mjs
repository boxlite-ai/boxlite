// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 BoxLite AI

// Convert CSS pixels to drawing units at the declared size. Removing the
// vector effect requires converting every length, including dash spacing.
export function fixedStrokes(svg, width, height) {
  const [, , vw, vh] = svg.match(/viewBox="([^"]+)"/)[1].split(' ').map(Number)
  const scale = Math.min(width / vw, height / vh)

  function convert(attribute, name, value) {
    const lengths = value?.split(' ') ?? []
    if (!lengths.length || (name !== 'stroke-dasharray' && lengths.length !== 1)) {
      throw new Error(`Unsupported SVG length: ${attribute}`)
    }
    const units = lengths.map(length => {
      if (!/^\d+(?:\.\d+)?$/.test(length) || !Number.isFinite(length / scale)) {
        throw new Error(`Unsupported SVG length: ${attribute}`)
      }
      return Number((length / scale).toFixed(7))
    })
    return `${name}="${units.join(' ')}"`
  }

  const input = svg.replace(/<path [^>]*vector-effect="non-scaling-stroke"[^>]*>/g, path =>
    path.replace(' vector-effect="non-scaling-stroke"', '')
      .replace(/\b(stroke-width|stroke-dasharray|stroke-dashoffset)\b(?:="([^"]*)")?/g, convert))
  if (input.includes('non-scaling-stroke')) throw new Error('Unsupported non-scaling element')
  return input
}
