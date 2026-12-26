/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { cn } from '@/lib/utils'
import { AsciiButton } from './ascii'
import { secretPresets, type SecretTemplate } from './secretPresets'
import { ChevronRight, LockKeyhole } from './ui/icon'

export function SecretIcon({ template }: { template: SecretTemplate }) {
  return template === 'custom' ? (
    <LockKeyhole aria-hidden className="size-5 shrink-0 text-muted-foreground" />
  ) : (
    <img src={`/providers/${template.name}.svg`} alt="" className="size-5 shrink-0 dark:invert" />
  )
}

interface Props {
  search?: string
  onSelect: (choice: SecretTemplate) => void
}

export function SecretTemplates({ search = '', onSelect }: Props) {
  const query = search.trim().toLowerCase()
  const matches = secretPresets.filter(({ name, host }) => name.includes(query) || host.includes(query))
  const choices: SecretTemplate[] = [...matches, 'custom']
  return (
    <div className="grid w-full min-w-0 max-w-2xl gap-2.5 sm:grid-cols-2">
      {!matches.length && <p role="status">No matching providers.</p>}
      {choices.map((choice) => {
        const custom = choice === 'custom'
        const title = custom ? 'Custom secret' : choice.provider
        const detail = custom ? 'Set your own hosts and headers' : choice.host
        return (
          <AsciiButton
            key={title}
            className={cn(
              'h-auto min-w-0 justify-start gap-3 whitespace-normal px-4 py-3 text-left',
              custom ? 'col-span-full border-dashed' : 'bg-card',
            )}
            onClick={() => onSelect(choice)}
          >
            <SecretIcon template={choice} />
            <span className="grid min-w-0 flex-1 gap-1 leading-snug">
              {title}
              <span className="text-meta font-normal text-muted-foreground [overflow-wrap:anywhere]">{detail}</span>
            </span>
            {custom && <ChevronRight aria-hidden />}
          </AsciiButton>
        )
      })}
    </div>
  )
}
