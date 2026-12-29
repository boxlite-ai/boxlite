/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

// Inspect original JSON before the parser can discard shadowed names. Leave
// syntax validation to the parser. Only decode values requested by the caller.
export function hasDuplicateMembers(
  text: string,
  visit?: (path: readonly string[], name: string, read: () => string) => void,
): boolean {
  const objects: Set<string>[] = []
  const path: string[] = []
  let key = ''
  let duplicate = false
  for (let i = 0; i < text.length; i++) {
    if (text[i] === '{') {
      objects.push(new Set())
      path.push(key)
      key = ''
    }
    if (text[i] === '}') {
      objects.pop()
      path.pop()
    }
    if (text[i] !== '"') continue
    const start = i
    while (++i < text.length && text[i] !== '"') {
      if (text[i] === '\\') i++
    }
    let next = i + 1
    while (next < text.length && /\s/.test(text[next])) next++
    const names = objects.at(-1)
    if (!names) continue
    if (text[next] !== ':') {
      visit?.(path, key, () => JSON.parse(text.slice(start, i + 1)))
      key = ''
      continue
    }
    key = JSON.parse(text.slice(start, i + 1))
    if (names.has(key)) {
      if (!visit) return true
      duplicate = true
    }
    names.add(key)
  }
  return duplicate
}
