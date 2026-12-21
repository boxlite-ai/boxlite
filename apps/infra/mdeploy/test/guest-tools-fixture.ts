import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { guestTools } from '../stack/guest-tools.ts'

// Use the production download, extraction and integrity checks with small local archives.
export function guestFixture(root: string) {
  const replacements = new Map<string, string>()
  const cases = guestTools.map(({ manifest, artifact }) => {
    const file = join(root, manifest.member)
    const archive = join(root, artifact.name)
    mkdirSync(dirname(file), { recursive: true })
    writeFileSync(file, manifest.file)
    execFileSync('tar', ['czf', archive, '-C', root, manifest.member])
    replacements.set(manifest.archiveSha256, createHash('sha256').update(readFileSync(archive)).digest('hex'))
    replacements.set(manifest.sha256, createHash('sha256').update(readFileSync(file)).digest('hex'))
    return `*/${artifact.prefix}/*) cp "${archive}" "$4"; exit $? ;;`
  })
  return {
    command: `case "$3" in\n${cases.join('\n')}\nesac`,
    render(script: string) {
      for (const [from, to] of replacements) script = script.replaceAll(from, to)
      return script
    },
  }
}
