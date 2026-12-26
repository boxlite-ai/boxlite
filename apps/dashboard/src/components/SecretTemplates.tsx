/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { cn } from '@/lib/utils'
import { AsciiButton } from './ascii'
import { commonPresets, secretPresets, validHost, type SecretTemplate } from './secretPresets'
import { ChevronRight, LockKeyhole } from './ui/icon'

export function SecretIcon({ template }: { template: SecretTemplate }) {
  return template === 'custom' ? (
    <LockKeyhole aria-hidden className="size-5 shrink-0 text-muted-foreground" />
  ) : (
    <img src={`/providers/${template.name}.svg`} alt="" className="size-5 shrink-0 dark:invert" />
  )
}

export function SavedSecretIcon({ hosts }: { hosts: string[] }) {
  // A user-defined collector accepts any hostname and cannot identify a provider.
  const preset =
    hosts.length === 1 ? secretPresets.find((item) => item.hostSuffix !== '' && validHost(item, hosts[0])) : undefined
  return <SecretIcon template={preset ?? 'custom'} />
}

interface Props {
  search?: string
  onSelect: (choice: SecretTemplate) => void
  onBrowse?: () => void
}

export function SecretTemplates({ search = '', onSelect, onBrowse }: Props) {
  const query = search.trim().toLowerCase()
  const matches = onBrowse
    ? commonPresets
    : secretPresets.filter(({ name, provider, host, service }) =>
        [name, provider, host, service].some((term) => term?.toLowerCase().includes(query)),
      )
  const choices: SecretTemplate[] = ['custom', ...matches]
  return (
    <div className="grid w-full min-w-0 max-w-2xl gap-2.5 sm:grid-cols-2">
      {!matches.length && (
        <p role="status" className="col-span-full text-center text-muted-foreground">
          No matching providers.
        </p>
      )}
      {choices.map((choice) => {
        const custom = choice === 'custom'
        const title = custom ? 'Custom secret' : choice.provider
        const detail = custom ? 'Set your own hosts and headers' : (choice.service ?? choice.host)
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
      {onBrowse && (
        <AsciiButton variant="quiet" className="col-span-full" onClick={onBrowse}>
          Browse all {secretPresets.length} providers <ChevronRight aria-hidden />
        </AsciiButton>
      )}
    </div>
  )
}
