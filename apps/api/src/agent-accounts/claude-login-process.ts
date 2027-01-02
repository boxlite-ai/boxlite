// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { stripVTControlCharacters } from 'node:util'
import { claudeEnv, claudeSession } from './claude-oauth'

// Only the CLI's manual link works when the browser cannot reach the CLI's localhost.
const LINK = /(?:^|\s)(https:\/\/claude\.ai\/oauth\/authorize\?[\w-]{45})(?=\s)/
const COMMAND = 'stty cols 2048 rows 40 && exec /usr/bin/timeout -k 2s 300 /usr/local/bin/claude auth login --claudeai'

/** An isolated terminal. Never forward the transcript, stderr or environment of this process. */
export class ClaudeLoginProcess {
  private output = ''
  private readonly closed: Promise<void>
  private failed = false
  private exited = false
  private submitted = false

  static async open() {
    const home = await mkdtemp(join(tmpdir(), 'claude-login-'))
    try {
      const child = spawn('/usr/bin/script', ['-qef', '-E', 'never', '-c', COMMAND, '/dev/null'], {
        cwd: home,
        env: claudeEnv(home),
      })
      return new ClaudeLoginProcess(child, home)
    } catch {
      await rm(home, { recursive: true, force: true })
      throw new Error('Could not start Claude sign-in')
    }
  }

  private constructor(
    private readonly child: ChildProcessWithoutNullStreams,
    private readonly home: string,
  ) {
    const fail = () => {
      this.failed = true
    }
    child.once('error', fail)
    child.stdin.on('error', fail)
    child.stderr.on('error', fail).resume()
    child.stdout
      .on('error', fail)
      .setEncoding('utf8')
      .on('data', (part: string) => {
        if (this.output.length + part.length > 65536) fail()
        else this.output += part
      })
    this.closed = new Promise((resolve) => {
      child.once('close', (status) => {
        if (status !== 0) fail()
        this.exited = true
        resolve()
      })
    })
  }

  get url(): string | undefined {
    if (this.failed || this.exited) throw new Error('Claude sign-in stopped')
    return LINK.exec(stripVTControlCharacters(this.output))?.[1]
  }

  submit(code: string) {
    if (this.submitted || !this.url) throw new Error('Claude sign-in is not ready')
    this.submitted = true
    this.output = ''
    this.child.stdin.write(code + '\r')
  }

  async session() {
    if (!this.submitted || this.failed) throw new Error('Claude sign-in failed')
    if (!this.exited) return
    return claudeSession(this.home)
  }

  async stop() {
    if (!this.exited) this.child.kill('SIGTERM')
    await this.closed
    this.output = ''
    await rm(this.home, { recursive: true, force: true })
  }
}
