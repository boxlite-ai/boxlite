/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { lazy, Suspense } from 'react'
import { ErrorBoundary } from 'react-error-boundary'
import { cn } from '@/lib/utils'
import { CopyButton } from './CopyButton'

const HighlightedCode = lazy(() => import('./HighlightedCode'))

interface CodeBlockProps {
  code: string
  language: string
  showCopy?: boolean
  preserveWhitespace?: boolean
  codeAreaClassName?: string
  className?: string
}

const CodeBlock: React.FC<CodeBlockProps> = ({
  code,
  language,
  showCopy = true,
  preserveWhitespace = false,
  codeAreaClassName,
  className,
}) => {
  const source = preserveWhitespace ? code : code.trim()

  return (
    <div
      className={cn(
        'relative min-w-0 max-w-full overflow-hidden rounded-none border border-border/80 bg-[hsl(var(--code-background))] shadow-sm dark:border-white/10',
        className,
      )}
    >
      <pre
        tabIndex={0}
        className={cn(
          'scroll-edge code-scroll-edge focus-visible:outline-offset-[-2px] scrollbar-elevated overflow-x-auto rounded-none p-4 text-body leading-6',
          // The copy button sits in this gutter, outside the scroller, so a long line never runs under it.
          showCopy && 'mr-11',
          codeAreaClassName,
        )}
      >
        <ErrorBoundary fallback={source}>
          <Suspense fallback={source}>
            <HighlightedCode code={source} language={language} />
          </Suspense>
        </ErrorBoundary>
      </pre>
      {showCopy && (
        <CopyButton
          value={source}
          variant="ghost"
          className="absolute right-2 top-2.5 bg-background/80 p-2 text-muted-foreground shadow-sm ring-1 ring-border/70 backdrop-blur hover:bg-muted hover:text-foreground"
        />
      )}
    </div>
  )
}

export default CodeBlock
