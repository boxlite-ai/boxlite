/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import type { AgentAccount, AgentItem, AgentModel, AgentRequest, AgentTool, FileChange } from '@/api/agents'

export type MockTurn = { id: string; status: string; error?: string; items: AgentItem[] }
export type MockAgent = {
  id: string
  boxId: string
  provider: string
  title: string | null
  turns: MockTurn[]
  queue: { id: string; text: string }[]
  requests: AgentRequest[]
  account?: string
  repository?: string
  model?: string
  reasoning?: string
}

const models = { opencode: ['openai/gpt-6.2', 'openai/gpt-6.2-mini'], codex: ['gpt-6.2-codex', 'gpt-6.2-mini'] }
export const mockModels = (provider: string): AgentAccount['models'] =>
  provider === 'openai' || provider === 'chatgpt'
    ? models
    : {
        opencode: [`${provider}/example-model`],
        ...(['foundry', 'bedrock', 'anthropic'].includes(provider) && { claude: ['example-model'] }),
        ...(provider === 'foundry' && { codex: ['gpt-example'] }),
        ...(provider === 'openrouter' && { pi: ['example-model'] }),
      }
/** The first model has effort levels, and the others have none. */
export const mockAgentModels = ({ provider, account = 'openai' }: MockAgent): AgentModel[] =>
  (mockModels(account)[provider] ?? []).map((id, index) => ({
    id,
    name: id,
    reasoning_levels: index ? [] : ['default', 'low', 'high'],
  }))
// Sample states only. The mock never asks for a sign-in and stores none.
export const mockAccounts = (): AgentAccount[] => [
  {
    provider: 'chatgpt',
    status: 'connected',
    connected_at: '2026-12-01T09:00:00Z',
    expires_at: '2027-03-01T09:00:00Z',
    models,
  },
  { provider: 'openai', status: 'none', models: {} },
  {
    provider: 'openrouter',
    status: 'connected',
    connected_at: '2026-12-20T09:00:00Z',
    models: {
      opencode: ['moonshotai/kimi-k3.2-flash', 'anthropic/claude-sonnet-5.6', 'openai/gpt-6.3-astra']
        .concat(Array.from({ length: 60 }, (_, i) => `example/model-${i + 1}`))
        .map((model) => `openrouter/${model}`),
    },
  },
  { provider: 'anthropic', status: 'none', models: {} },
  { provider: 'ollama', status: 'expired', connected_at: '2026-12-10T09:00:00Z', models: {} },
  { provider: 'opencode-go', status: 'none', models: {} },
  { provider: 'grok', status: 'none', models: {} },
  { provider: 'grok-build', status: 'unavailable', models: {} },
  { provider: 'muse', status: 'none', models: {} },
  { provider: 'aster', status: 'unavailable', models: {} },
  { provider: 'foundry', status: 'none', models: {} },
  { provider: 'bedrock', status: 'none', models: {} },
  { provider: 'openai-compatible', status: 'none', models: {} },
  { provider: 'anthropic-compatible', status: 'none', models: {} },
  { provider: 'claude', status: 'in_box', models: {} },
  { provider: 'google', status: 'unavailable', models: {} },
  { provider: 'muse-plan', status: 'unavailable', models: {} },
  { provider: 'codex-cli', status: 'in_box', models: {} },
  { provider: 'copilot', status: 'unavailable', models: {} },
]

// The items that the API returns for OpenCode 2.2.2 and Codex 0.177.4. Both agents do the same task.
const patch = `@@ -1,5 +1,6 @@
 export async function retry<T>(run: () => Promise<T>, attempts = 3) {
-  for (let i = 0; i < attempts; i++) {
+  for (let i = 1; i <= attempts; i++) {
     try { return await run() } catch (error) {
       if (i === attempts) throw error
+      await delay(100 * 2 ** i)
     }
`
const reply = `Retries now stop after **3 attempts** and wait longer each time.

| Attempt | Wait before the next attempt | What the caller sees when this attempt fails |
| --- | --- | --- |
| 1 | 200 ms | Nothing; \`retry\` tries again |
| 2 | 400 ms | Nothing; \`retry\` tries again |
| 3 | None | The original error |

\`\`\`ts
const user = await retry(() => fetchUser(id, { signal: AbortSignal.timeout(2_000), cache: 'no-store' }), 3)
\`\`\`

The background is in [the backoff guide](https://example.com/backoff).`
const thinking = 'The loop never reaches its last check.\n`i` starts at 0, so `i === attempts` is never true.'
const task = 'Fix the retry helper.\nKeep its signature.'
const output = ' ✓ src/retry.test.ts (4 tests) 12ms\n\n Test Files  1 passed (1)\n      Tests  4 passed (4)\n'
const newTest = "import { expect, it } from 'vitest'\nit('stops after three attempts', async () => {})\n"

export const mockItem = (turn: string, id: string, type: AgentItem['type'], fields: Partial<AgentItem>): AgentItem => ({
  id,
  turn_id: turn,
  type,
  status: 'completed',
  text: null,
  tool: null,
  plan: null,
  error: null,
  truncated: false,
  ...fields,
})
export const mockMessage = (turn: string, id: string, text: string) => mockItem(turn, id, 'user_message', { text })
const tool = (turn: string, id: string, name: string, call: Partial<AgentTool>, fields: Partial<AgentItem> = {}) =>
  mockItem(turn, id, 'tool_call', {
    tool: { name, title: null, input: null, output: null, changes: [], ...call },
    ...fields,
  })
const change = (kind: FileChange['kind'], path: string, text: string) => ({ kind, path, old_path: null, patch: text })
const command = (line: string) => ({ title: line, input: { command: line } })

const OPENCODE = 'msg_mockretry'
const CODEX = 'turn_mockretry'
export const mockAgents = (): MockAgent[] => [
  {
    id: 'ses_mockretry',
    boxId: 'mock-box-agent-1',
    provider: 'opencode',
    title: 'Fix the retry helper',
    account: 'chatgpt',
    repository: 'octocat/Hello-World',
    requests: [
      {
        id: 'per_mockread',
        turn_id: OPENCODE,
        kind: { type: 'permission', tool: 'shell', arguments: { resources: ['git push origin fix-retry'] } },
      },
    ],
    queue: [],
    turns: [
      {
        id: OPENCODE,
        status: 'running',
        items: [
          mockMessage(OPENCODE, OPENCODE, task),
          mockItem(OPENCODE, 'msg_mockreply:reasoning:0', 'reasoning', { text: thinking }),
          mockItem(OPENCODE, 'msg_mockreply:call_plan', 'plan', {
            plan: [
              { content: 'Find the off-by-one error', status: 'completed' },
              { content: 'Add backoff', status: 'completed' },
              { content: 'Push the branch', status: 'in_progress' },
            ],
          }),
          tool(OPENCODE, 'msg_mockreply:call_read', 'read', {
            title: 'src/retry.ts',
            input: { path: 'src/retry.ts' },
            output: '1: export async function retry<T>(',
          }),
          tool(OPENCODE, 'msg_mockreply:call_edit', 'edit', {
            title: 'src/retry.ts',
            input: { path: 'src/retry.ts' },
            output: 'Edited src/retry.ts (1 replacement)',
            changes: [change('modify', 'src/retry.ts', patch)],
          }),
          tool(OPENCODE, 'msg_mockreply:call_lint', 'shell', command('yarn lint'), {
            status: 'failed',
            error: { message: 'Command not found: yarn' },
          }),
          tool(OPENCODE, 'msg_mockreply:call_test', 'shell', {
            ...command('npx vitest run src/retry.test.ts'),
            output,
          }),
          mockItem(OPENCODE, 'msg_mockreply:text:6', 'agent_message', { text: reply }),
          tool(OPENCODE, 'msg_mockreply:call_push', 'shell', command('git push origin fix-retry'), {
            status: 'in_progress',
          }),
        ],
      },
    ],
  },
  {
    id: 'codex_mockretry',
    boxId: 'mock-box-running',
    provider: 'codex',
    title: null,
    requests: [],
    queue: [],
    turns: [
      {
        id: CODEX,
        status: 'completed',
        items: [
          mockMessage(CODEX, 'item_1', task),
          mockItem(CODEX, 'item_2', 'reasoning', { text: thinking }),
          mockItem(CODEX, 'item_3', 'agent_message', {
            text: '1. Find the off-by-one error\n2. Add backoff\n3. Add a test',
          }),
          tool(CODEX, 'item_4', 'apply_patch', {
            title: 'src/retry.ts',
            changes: [change('modify', 'src/retry.ts', patch), change('add', 'src/retry.test.ts', newTest)],
          }),
          tool(CODEX, 'item_5', 'shell', { ...command("/bin/bash -lc 'npx vitest run src/retry.test.ts'"), output }),
          mockItem(CODEX, 'item_6', 'agent_message', { text: reply }),
        ],
      },
    ],
  },
]
