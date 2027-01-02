// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { agentModels, type Fields, wireFormat } from './key-providers'
import { CODEX_VERSION } from './openai.client'

describe('additional agent and model combinations', () => {
  it.each([
    ['claude', 'anthropic', 'messages'],
    ['claude', 'anthropic-compatible', 'messages'],
    ['claude', 'ollama', 'messages'],
    ['codex', 'ollama', 'responses'],
    ['pi', 'opencode-go', 'chat'],
    ['pi', 'aster', 'chat'],
    ['pi', 'openrouter', 'chat'],
    ['pi', 'ollama', 'chat'],
    ['muse', 'muse', 'responses'],
  ])('offers %s only after enabling the %s pairing', (agent, provider, format) => {
    expect(agentModels(provider, ['m'])[agent]).toBeUndefined()
    expect(agentModels(provider, ['m'], {}, [agent + ':' + provider])[agent]).toEqual(['m'])
    expect(wireFormat(agent, provider, 'm')).toBe(format)
  })
  it('offers a ChatGPT account from a one-time code to Codex only', () => {
    expect(agentModels('chatgpt', ['m'], {}, ['opencode:chatgpt'], true)).toEqual({ codex: ['m'] })
    expect(agentModels('chatgpt', ['m'])).toEqual({ codex: ['m'], opencode: ['openai/m'] })
  })
  it('asks for the models of the Codex that our Boxes run', () => {
    const pinned = readFileSync(join(__dirname, '../../../infra/mdeploy/runner-codex/codex.json'), 'utf8')
    expect(pinned).toContain(`/rust-v${CODEX_VERSION}/`)
  })
  it('never enables unsupported combinations, even if configured', () => {
    expect(agentModels('grok', ['m'], {}, ['grok-build:grok', 'pi:grok', 'codex:grok'])).toEqual({
      opencode: ['xai/m'],
    })
  })
  it('separates Messages and Responses deployments and preserves the OpenCode IDs', () => {
    const fields: Fields = { resource: 'example', deployments: 'fast', claude: 'long' }
    expect(agentModels('foundry', ['fast', 'long'], fields, ['claude:foundry', 'codex:foundry'])).toEqual({
      codex: ['fast'],
      claude: ['long'],
      opencode: ['foundry/fast', 'foundry/long'],
    })
    expect(
      agentModels('bedrock', ['openai.gpt-6', 'us.anthropic.claude-sonnet-5'], {}, ['claude:bedrock']).claude,
    ).toEqual(['us.anthropic.claude-sonnet-5'])
  })
})
