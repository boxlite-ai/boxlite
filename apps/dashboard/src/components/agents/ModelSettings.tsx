// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { AgentModels, SendOptions } from '@/api/agents'
import { ModelPicker, Option, Picker } from './pickers'

const effortName = (level: string) => (level === 'xhigh' ? 'Extra high' : level[0].toUpperCase() + level.slice(1))

/** The model and effort of the next message. Shows only what the agent offers a choice of. */
export function ModelSettings({
  agent,
  data: { models, current },
  choice = current,
  choose,
  busy,
  onOpen,
}: {
  agent: string
  data: AgentModels
  /** What the person picked since the last message. */
  choice?: SendOptions
  choose: (choice?: SendOptions) => void
  /** Why the agent cannot change its model now. */
  busy?: string
  onOpen: () => void
}) {
  // What the agent works with now stays in sight, whatever was picked before.
  // Codex names no level for its default, and OpenCode calls it `default`.
  const { model, reasoning = 'default' } = busy ? current : choice
  const levels = models.find(({ id }) => id === model)?.reasoning_levels ?? []
  const state = { disabled: !!busy, onOpen }
  return (
    <>
      {models.length > 1 && (
        <ModelPicker
          {...state}
          title={busy}
          agent={agent}
          model={model ?? ''}
          models={models.map(({ id }) => id)}
          pick={(id) => choose(id === current.model ? undefined : { model: id })}
        />
      )}
      {levels.length > 1 && (
        <Picker {...state} title={busy ?? 'Effort'} label="Effort" value={effortName(reasoning)}>
          {levels.map((level) => (
            <Option key={level} on={level === reasoning} onSelect={() => choose({ model, reasoning: level })}>
              {effortName(level)}
            </Option>
          ))}
        </Picker>
      )}
    </>
  )
}
