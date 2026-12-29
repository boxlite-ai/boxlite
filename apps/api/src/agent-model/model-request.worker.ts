// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { parentPort, workerData } from 'node:worker_threads'

export type Checked = Uint8Array<ArrayBuffer> | 'json' | 'model'

/** Answers the request as the provider will read it, or what is wrong with it. */
export function checkModel(chunks: Uint8Array[], model: string): Checked {
  let request
  try {
    const decoder = new TextDecoder('utf-8', { fatal: true })
    const text = chunks.map((chunk) => decoder.decode(chunk, { stream: true })).join('') + decoder.decode()
    request = JSON.parse(text)
  } catch {
    return 'json'
  }
  if (request?.model !== model || Object.hasOwn(request, 'models')) return 'model'
  // The provider must interpret the same model even if the input contained duplicate JSON names.
  return new TextEncoder().encode(JSON.stringify(request))
}

if (workerData?.modelRequest) {
  const { chunks, model } = workerData.modelRequest
  const checked = checkModel(chunks, model)
  parentPort?.postMessage(checked, typeof checked === 'string' ? [] : [checked.buffer])
}
