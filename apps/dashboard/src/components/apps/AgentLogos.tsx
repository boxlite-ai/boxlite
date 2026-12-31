/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ClaudeMark, CodexMark, CopilotMark, CursorMark, WindsurfMark } from '@/assets/AgentLogos'
import { cn } from '@/lib/utils'

export function AgentLogos({ className }: { className?: string }) {
  return (
    <span
      role="group"
      aria-label="Works with these coding agents"
      className={cn('inline-flex flex-wrap items-center gap-3 text-muted-foreground [&>svg]:size-4', className)}
    >
      <ClaudeMark title="Claude Code" />
      <CursorMark title="Cursor" />
      <CodexMark title="Codex" />
      <WindsurfMark title="Windsurf" />
      <CopilotMark title="GitHub Copilot" />
    </span>
  )
}
