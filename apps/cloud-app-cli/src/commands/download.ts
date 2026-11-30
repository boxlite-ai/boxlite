import { MicrocloudError } from '@boxlite-ai/cloud-app-shared'
import { randomUUID } from 'node:crypto'
import { createWriteStream } from 'node:fs'
import { rename, rm, stat } from 'node:fs/promises'
import { resolve } from 'node:path'
import { pipeline } from 'node:stream/promises'
import type { Ctx } from '../context.js'

/** Keep an existing destination intact until every byte of the download has arrived. */
export async function download(
  ctx: Ctx,
  output: string,
  source: () => Promise<AsyncIterable<Uint8Array>>,
): Promise<void> {
  if (ctx.json && output === '-') throw new MicrocloudError('usage', 'choose an output file when using --json')
  const bytes = await source()
  if (output === '-') {
    await pipeline(bytes, ctx.io.binaryStdout ?? ctx.io.stdout, { end: false })
    return
  }
  const destination = resolve(ctx.cwd, output)
  const partial = `${destination}.${randomUUID()}.partial`
  try {
    await pipeline(bytes, createWriteStream(partial, { flags: 'wx', mode: 0o600 }))
    const size = (await stat(partial)).size
    await rename(partial, destination)
    ctx.out.data({ file: output, bytes: size })
    ctx.out.line(`wrote ${output} (${size} bytes)`)
  } finally {
    await rm(partial, { force: true })
  }
}
