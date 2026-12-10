/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RoutePath } from '@/enums/RoutePath'
import type { AppDetail } from '@/lib/apps/types'
import { useState } from 'react'
import { Link } from 'react-router-dom'
import { AgentLogos } from './AgentLogos'
import { AppletAgentGuideLink, PromptBlock, SectionTitle } from './spec'
import { ToolButton } from './SubNav'

export function AgentHandoffPanel({ app }: { app: AppDetail }) {
  const [open, setOpen] = useState(true)
  const draft = app.status === 'draft'
  return (
    <section className="flex flex-col">
      <SectionTitle
        title={draft ? 'Start building with your agent' : 'Keep building with your agent'}
        right={
          <>
            <AgentLogos className="mr-3 hidden sm:inline-flex" />
            {!draft && <ToolButton onClick={() => setOpen((visible) => !visible)}>{open ? 'Hide' : 'Show'}</ToolButton>}
          </>
        }
      />
      {(draft || open) && (
        <div className="flex flex-col gap-4 font-sans text-body">
          <div className="space-y-2">
            <h3 className="font-medium">1. Create an API key</h3>
            <p className="text-muted-foreground">
              Your agent needs an API key to build and publish your app on BoxLite. Create one in{' '}
              <Link to={RoutePath.KEYS} className="underline">
                API Keys
              </Link>{' '}
              with permission to view and manage apps, then follow your agent’s instructions to connect.
            </p>
          </div>
          <div className="space-y-2">
            <h3 className="font-medium">2. {draft ? 'Start building' : 'Keep building'}</h3>
            <p className="text-muted-foreground">
              The prompt includes the <AppletAgentGuideLink />. Copy it to your coding agent and describe what you want
              to {draft ? 'build' : 'change'}.
            </p>
            <PromptBlock text={app.handoffPrompt} compact={!draft} />
          </div>
        </div>
      )}
    </section>
  )
}
