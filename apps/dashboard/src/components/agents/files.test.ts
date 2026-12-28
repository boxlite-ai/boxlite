// @vitest-environment node
// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { execFileSync } from 'node:child_process'
import axios from 'axios'
import { expect, it } from 'vitest'
import { agentsApi } from '@/api/agents'
import { toUpload } from './files'

const names = (...files: string[]) =>
  toUpload(
    files.map((name) => new File([], name)),
    'id',
  ).map(({ path }) => path.replace('/home/boxlite/uploads/id/', ''))

it.each([
  ['shot.png', 'shot.png'],
  ['My notes.txt', 'My notes.txt'],
  ['../../etc/passwd', '.. .. etc passwd'],
  ['a\\b.txt', 'a b.txt'],
  ['one\n- /etc/passwd', 'one - etc passwd'],
  ['\u202egnp.exe', 'gnp.exe'],
  ['..', 'file'],
  ['', 'file'],
  ['.env', '.env'],
  ['名前.pdf', '名前.pdf'],
])('names an attached %j inside its own folder', (given, name) => {
  expect(names(given)).toEqual([name])
})

it('keeps a long name short enough for Linux, with its extension', () => {
  const [name] = names('😀'.repeat(100) + '.png')
  expect(new TextEncoder().encode(name).length).toBeLessThanOrEqual(255)
  expect(name).toMatch(/^(😀)+\.png$/u)
})

it('gives every file its own name', () => {
  expect(names('a.txt', 'a.txt', 'a-2.txt', 'a.txt')).toEqual(['a.txt', 'a-2.txt', 'a-2-2.txt', 'a-3.txt'])
})

it.each([0, 1, 512, 1_000_003])('packs a file of %i bytes that tar reads back unchanged', async (size) => {
  const content = Buffer.alloc(size, 'boxlite')
  let archive = Buffer.alloc(0)
  const http = axios.create({
    adapter: async (config) => {
      archive = Buffer.from(await (config.data as Blob).arrayBuffer())
      return { data: '', status: 204, statusText: '', headers: {}, config }
    },
  })
  await agentsApi(http, 'org').upload('b', '/home/boxlite/uploads/id/a', new File([content], 'a'))
  expect(archive.length % 512).toBe(0)
  expect(execFileSync('tar', ['-tf', '-'], { input: archive }).toString()).toBe('file\n')
  expect(execFileSync('tar', ['-xOf', '-'], { input: archive, maxBuffer: 4e6 }).equals(content)).toBe(true)
})
