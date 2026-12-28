// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { spawn, spawnSync } from 'node:child_process'
import { createHash, randomBytes } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { boxCommand, INSTALL_PROGRAM, programArgs } from './terminal-programs'

// macOS has it only in newer versions. CI and the Box always do.
const itWithTimeout = spawnSync('timeout', ['1', 'true']).status === 0 ? it : it.skip
jest.setTimeout(30_000)

describe('the script that installs a terminal agent', () => {
  const PROGRAM = '#!/bin/sh\necho works\n'
  const right = createHash('sha256').update(PROGRAM).digest('hex')
  let dir: string
  let target: string

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'terminal-program-'))
    target = join(dir, 'installed', 'program')
    mkdirSync(join(dir, 'package'))
    writeFileSync(join(dir, 'package', 'program'), PROGRAM)
    spawnSync('tar', ['-czf', join(dir, 'build.tgz'), '-C', dir, 'package/program'])
    // The Box is Linux, and this test may run elsewhere.
    mkdirSync(join(dir, 'bin'))
    writeFileSync(join(dir, 'bin', 'uname'), '#!/bin/sh\necho "$MACHINE"\n', { mode: 0o755 })
    if (spawnSync('sha256sum', ['/dev/null']).status !== 0)
      writeFileSync(join(dir, 'bin', 'sha256sum'), '#!/bin/sh\nexec shasum -a 256 "$@"\n', { mode: 0o755 })
    if (spawnSync('sha512sum', ['/dev/null']).status !== 0)
      writeFileSync(join(dir, 'bin', 'sha512sum'), '#!/bin/sh\nexec shasum -a 512 "$@"\n', { mode: 0o755 })
  })
  afterEach(() => rmSync(dir, { recursive: true, force: true }))

  const install = (machine: string, x64: string, arm64: string, file = 'package/program') => {
    const url = pathToFileURL(join(dir, 'build.tgz')).href
    return spawnSync('sh', ['-ec', INSTALL_PROGRAM, 'sh', target, file, url, x64, url, arm64], {
      env: { PATH: `${join(dir, 'bin')}:${process.env.PATH}`, MACHINE: machine },
      encoding: 'utf8',
    })
  }
  const wrong = '0'.repeat(64)

  it.each(['muse', 'gemini', 'pi'] as const)('checks %s before installing the native distribution', (agent) => {
    const [, file, x86, x86Sum, arm, armSum] = programArgs(agent)
    const algorithm = agent === 'gemini' ? 'sha512' : 'sha256'
    const archive = join(dir, 'build.tgz')
    if (agent === 'muse') writeFileSync(archive, PROGRAM)
    else {
      const entry = agent === 'gemini' ? 'antigravity' : 'pi'
      if (agent === 'pi') {
        mkdirSync(join(dir, 'pi'))
        writeFileSync(join(dir, 'pi', 'helper'), 'bundled')
      }
      writeFileSync(join(dir, agent === 'pi' ? 'pi/pi' : entry), PROGRAM, { mode: 0o755 })
      expect(spawnSync('tar', ['-czf', archive, '-C', dir, entry]).status).toBe(0)
    }
    const sum = createHash(algorithm).update(readFileSync(archive)).digest('hex')
    expect(x86).toMatch(/^https:\/\//)
    expect(arm).not.toBe(x86)
    for (const pin of [x86Sum, armSum]) expect(pin).toMatch(new RegExp(`^[a-f0-9]{${sum.length}}$`))
    expect(install('aarch64', sum, wrong, file)).toMatchObject({ status: 1, stderr: 'wrong checksum\n' })
    expect(existsSync(target)).toBe(false)
    const outcome = install('aarch64', wrong, sum, file)
    expect({ status: outcome.status, stderr: outcome.stderr }).toEqual({ status: 0, stderr: '' })
    const binary = agent === 'pi' ? join(target, 'pi') : target
    expect(readFileSync(binary, 'utf8')).toBe(PROGRAM)
    expect(statSync(binary).mode & 0o777).toBe(0o755)
    if (agent === 'pi') expect(readFileSync(join(target, 'helper'), 'utf8')).toBe('bundled')
  })

  it.each([
    ['x86_64', right, wrong],
    ['aarch64', wrong, right],
  ])('installs the build for %s when its checksum is right', (machine, x64, arm64) => {
    expect(install(machine, x64, arm64)).toMatchObject({ status: 0, stderr: '' })
    expect(readFileSync(target, 'utf8')).toBe(PROGRAM)
    expect(statSync(target).mode & 0o777).toBe(0o755)
  })

  it('goes on with what an earlier attempt got', () => {
    const archive = readFileSync(join(dir, 'build.tgz'))
    mkdirSync(join(dir, 'installed'))
    writeFileSync(`${target}.tgz.part`, archive.subarray(0, 40))
    // Only the rest may be read again.
    writeFileSync(join(dir, 'build.tgz'), Buffer.concat([Buffer.alloc(40), archive.subarray(40)]))
    expect(install('x86_64', right, wrong)).toMatchObject({ status: 0, stderr: '' })
    expect(readFileSync(target, 'utf8')).toBe(PROGRAM)
  })

  itWithTimeout('leaves nothing running that could spoil the next attempt when its time is up', async () => {
    const program = randomBytes(1_000_000)
    writeFileSync(join(dir, 'package', 'program'), program)
    spawnSync('tar', ['-czf', join(dir, 'build.tgz'), '-C', dir, 'package/program'])
    const archive = readFileSync(join(dir, 'build.tgz'))
    const slow = createServer((request, response) => {
      const from = Number(/bytes=(\d+)-/.exec(request.headers.range ?? '')?.[1] ?? 0)
      if (from) {
        // Late and then fast, so a download that runs on writes both before and after it.
        const range = `bytes ${from}-${archive.length - 1}/${archive.length}`
        response.writeHead(206, { 'content-length': archive.length - from, 'content-range': range })
        setTimeout(() => response.end(archive.subarray(from)), 250)
        return
      }
      response.writeHead(200, { 'content-length': archive.length })
      let at = 0
      const timer = setInterval(() => response.write(archive.subarray(at, (at += 50_000))), 100)
      response.on('close', () => clearInterval(timer))
    })
    await new Promise<void>((ready) => slow.listen(0, '127.0.0.1', ready))
    const url = `http://127.0.0.1:${(slow.address() as AddressInfo).port}/build.tgz`
    const sum = createHash('sha256').update(program).digest('hex')
    const env = { ...process.env, PATH: `${join(dir, 'bin')}:${process.env.PATH}`, MACHINE: 'x86_64' }
    const attempt = (seconds: number) => {
      const { command, args } = boxCommand(INSTALL_PROGRAM, [target, 'package/program', url, sum, url, sum], seconds)
      const child = spawn(command, args, { env, stdio: 'ignore' })
      // The Runner ends only the process it started.
      const runner = setTimeout(() => child.kill('SIGKILL'), seconds * 1000 + 300)
      return new Promise((ended, failed) => {
        child.on('error', failed)
        child.on('exit', ended)
      }).finally(() => clearTimeout(runner))
    }
    try {
      const first = await attempt(1)
      const second = await attempt(20)
      expect({ first, second, installed: existsSync(target) && readFileSync(target).equals(program) }).toEqual({
        first: 124,
        second: 0,
        installed: true,
      })
    } finally {
      slow.closeAllConnections()
      slow.close()
    }
  })

  it.each([
    ['another file came', 'x86_64', wrong, right, 'wrong checksum'],
    ['there is no build for the machine', 'riscv64', right, right, 'no build for riscv64'],
  ])('installs nothing when %s', (_, machine, x64, arm64, reason) => {
    const { status, stderr } = install(machine, x64, arm64)
    expect([status, stderr.trim()]).toEqual([1, reason])
    expect([target, `${target}.tgz`].filter(existsSync)).toEqual([])
  })
})
