/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import type { AgentAccount, AgentRequest, HistoryTurn } from '@/api/agents'

export type MockAgent = {
  id: string
  boxId: string
  provider: string
  title: string | null
  turns: HistoryTurn[]
  queue: { id: string; type: string; text?: string }[]
  requests: AgentRequest[]
  account?: string
  repository?: string
}

const models = { opencode: ['openai/gpt-6.2', 'openai/gpt-6.2-mini'], codex: ['gpt-6.2-codex', 'gpt-6.2-mini'] }
// Sample states only. The mock never asks for a sign-in and stores none.
export const mockAccounts = (): AgentAccount[] => [
  {
    provider: 'chatgpt',
    status: 'connected',
    connected_at: '2026-12-01T09:00:00Z',
    expires_at: '2027-03-01T09:00:00Z',
    models,
  },
  { provider: 'claude', status: 'none', models: {} },
  { provider: 'copilot', status: 'unavailable', models: {} },
]

// Records follow the shapes the Runner forwards: OpenCode 2.2.2 session messages
// and Codex 0.177.4 thread items. Both agents do the same task.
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

const todo = (content: string, status: string) => ({ content, status })
const tool = (id: string, name: string, state: object) => ({ type: 'tool', id, name, state })
const done = (input: object, text: string, metadata = {}) => ({
  status: 'completed',
  input,
  content: [{ type: 'text', text }],
  metadata,
})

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
        kind: { type: 'permission', tool: 'shell', arguments: { resources: ['git push origin fix-retry'] } },
      },
    ],
    queue: [],
    turns: [
      {
        id: 'msg_mockretry',
        status: 'running',
        items: [
          { id: 'msg_mockretry', type: 'user', text: task },
          {
            id: 'msg_mockreply',
            type: 'assistant',
            content: [
              { type: 'reasoning', text: thinking },
              tool(
                'call_plan',
                'todowrite',
                done({}, 'Todos updated', {
                  todos: [
                    todo('Find the off-by-one error', 'completed'),
                    todo('Add backoff', 'completed'),
                    todo('Push the branch', 'in_progress'),
                  ],
                }),
              ),
              tool('call_read', 'read', done({ path: 'src/retry.ts' }, '1: export async function retry<T>(')),
              tool(
                'call_edit',
                'edit',
                done({ path: 'src/retry.ts' }, 'Edited src/retry.ts (1 replacement)', {
                  files: [{ file: 'src/retry.ts', status: 'modified', additions: 2, deletions: 1, patch }],
                }),
              ),
              tool('call_lint', 'shell', {
                status: 'error',
                input: { command: 'yarn lint' },
                error: { type: 'tool', message: 'Command not found: yarn' },
              }),
              tool('call_test', 'shell', done({ command: 'npx vitest run src/retry.test.ts' }, output, { exit: 0 })),
              { type: 'text', text: reply },
              tool('call_push', 'shell', {
                status: 'running',
                input: { command: 'git push origin fix-retry' },
                metadata: {},
              }),
            ],
          },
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
        id: 'turn_mockretry',
        status: 'completed',
        items: [
          { id: 'item_1', type: 'user', content: [{ type: 'text', text: task }] },
          { id: 'item_2', type: 'reasoning', summary: [thinking], content: [] },
          { id: 'item_3', type: 'plan', text: '1. Find the off-by-one error\n2. Add backoff\n3. Add a test' },
          {
            id: 'item_4',
            type: 'fileChange',
            status: 'completed',
            changes: [
              { path: 'src/retry.ts', kind: { type: 'update', move_path: null }, diff: patch },
              { path: 'src/retry.test.ts', kind: { type: 'add' }, diff: newTest },
            ],
          },
          {
            id: 'item_5',
            type: 'commandExecution',
            command: 'npx vitest run src/retry.test.ts',
            status: 'completed',
            aggregatedOutput: output,
            exitCode: 0,
          },
          { id: 'item_6', type: 'assistant', text: reply },
        ],
      },
    ],
  },
]
