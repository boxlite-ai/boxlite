// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0

export const MAX_FILES = 10
export const MAX_FILE_BYTES = 20 * 1024 * 1024
export const TOO_MUCH = 'A message takes up to 10 files of 20 MB each.'

/** Outside the repository, so that an agent does not commit these files by accident. */
const UPLOADS = '/home/boxlite/uploads'
/** Linux allows 255 bytes in one name. The rest leaves room for a number. */
const MAX_NAME_BYTES = 240

export type Upload = { path: string; file: File }[]

/** A name that stays inside its folder and on one line of the message. */
function safeName(name: string) {
  const [, stem, extension] = /^(.+?)(\.[^.]{1,16})?$/.exec(name.replace(/[\p{C}\p{Z}/\\]+/gu, ' ').trim()) ?? []
  let short = stem ?? ''
  // Whole characters only, because half of one cannot be sent.
  while (new TextEncoder().encode(short + (extension ?? '')).length > MAX_NAME_BYTES)
    short = Array.from(short).slice(0, -1).join('')
  // Without a stem the name could be `.` or `..`, which are folders.
  return { stem: short.replace(/^\.+$/, '') || 'file', extension: extension ?? '' }
}

/** Where each file goes in the Box: a new folder per message, with a number after a name that repeats. */
export function toUpload(files: File[], folder: string): Upload {
  const taken = new Set<string>()
  return files.map((file) => {
    const { stem, extension } = safeName(file.name)
    let name = stem + extension
    for (let copy = 2; taken.has(name); copy++) name = `${stem}-${copy}${extension}`
    taken.add(name)
    return { path: `${UPLOADS}/${folder}/${name}`, file }
  })
}

/** The message as the agent gets it. It opens the files with its own tools. */
export const withPaths = (text: string, upload: Upload) =>
  [text.trim(), 'Attached files:\n' + upload.map(({ path }) => '- ' + path).join('\n')].filter(Boolean).join('\n\n')
