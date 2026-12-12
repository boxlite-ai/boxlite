/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { PromptBlock } from './spec'

/** Capability setup uses a user request, with the same layout across app tabs. */
export function AgentEmptyState({
  title,
  description,
  prompt,
}: {
  title: string
  description: string
  prompt: string
}) {
  return (
    <div className="flex flex-col items-center justify-center gap-6 px-6 py-12 text-center font-sans">
      <div className="space-y-2">
        <h3 className="text-body font-semibold text-foreground">{title}</h3>
        <p className="text-body text-muted-foreground">{description}</p>
      </div>
      <div className="w-full max-w-3xl text-left [&_pre]:font-sans">
        <PromptBlock text={prompt} forAgent />
      </div>
    </div>
  )
}
