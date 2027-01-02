// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useState, type ReactNode } from 'react'
import { Button } from '@/components/ui/button'
import { Command, CommandEmpty, CommandInput, CommandItem, CommandList } from '@/components/ui/command'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Check, ChevronDown } from '@/components/ui/icon'
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover'
import type { Mark } from './catalog'

type Trigger = { label: string; value: string; disabled: boolean; title?: string; Icon?: Mark }
export function PickerButton({ label, value, Icon, ...props }: Trigger) {
  return (
    <Button
      {...props}
      type="button"
      variant="outline"
      size="sm"
      className="max-w-full gap-1.5 px-2 disabled:opacity-75"
      aria-label={`${label}: ${value}`}
    >
      {Icon && <Icon aria-hidden className="size-4" />}
      <span className="max-w-44 truncate">{value}</span>
      <ChevronDown aria-hidden className="size-3 text-muted-foreground" />
    </Button>
  )
}
export function Picker({ children, onOpen, ...button }: Trigger & { onOpen?: () => void; children: ReactNode }) {
  return (
    <DropdownMenu onOpenChange={(open) => open && onOpen?.()}>
      <DropdownMenuTrigger asChild disabled={button.disabled}>
        <PickerButton {...button} />
      </DropdownMenuTrigger>
      {/* Scrolling under a stationary pointer can leave every option out of the Tab order. */}
      <DropdownMenuContent align="start" tabIndex={0} className="min-w-60 max-w-[calc(100vw-2rem)]">
        <DropdownMenuLabel>{button.label}</DropdownMenuLabel>
        {children}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
export function Option({
  on,
  note,
  Icon,
  children,
  ...props
}: {
  on: boolean
  note?: string
  Icon?: Mark
  disabled?: boolean
  onSelect: () => void
  children: ReactNode
}) {
  return (
    <DropdownMenuItem {...props} className="gap-2">
      {Icon && <Icon aria-hidden className="size-4" />}
      <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">{children}</span>
      {note && <span className="pl-4 text-meta text-muted-foreground">{note}</span>}
      <Check aria-label={on ? 'Selected' : undefined} className={on ? 'size-4' : 'size-4 opacity-0'} />
    </DropdownMenuItem>
  )
}
type ModelChoice = {
  agent: string
  label?: string
  /** Empty when the agent does not say which one it uses. */
  model: string
  models: string[]
  disabled: boolean
  title?: string
  onOpen?: () => void
  pick: (model: string) => void
}
/** From here on, finding a model by reading the list takes longer than typing a part of its name. */
const SEARCHABLE = 12
export const modelName = (model: string, agent: string) =>
  agent === 'opencode' ? model.slice(model.indexOf('/') + 1) : model

export function ModelPicker(choice: ModelChoice) {
  const { agent, model, models, pick, label = 'Model', ...button } = choice
  if (models.length > SEARCHABLE) return <ModelSearch {...choice} />
  return (
    <Picker {...button} label={label} value={modelName(model, agent) || 'Default'}>
      {models.map((item) => (
        <Option key={item} on={item === model} onSelect={() => pick(item)}>
          {modelName(item, agent)}
        </Option>
      ))}
    </Picker>
  )
}
/** For a provider with hundreds of models. */
function ModelSearch({ agent, model, models, onOpen, pick, label = 'Model', ...button }: ModelChoice) {
  const [open, setOpen] = useState(false)
  return (
    <Popover
      open={open}
      onOpenChange={(next) => {
        if (next) onOpen?.()
        setOpen(next)
      }}
    >
      <PopoverTrigger asChild>
        <PickerButton {...button} label={label} value={modelName(model, agent) || 'Default'} />
      </PopoverTrigger>
      <PopoverContent align="start" collisionPadding={8} className="w-96 max-w-[calc(100vw-2rem)] p-0">
        <Command defaultValue={model} className="max-h-[calc(var(--radix-popover-content-available-height)-2px)]">
          <CommandInput placeholder="Search models" aria-label="Search models" />
          <CommandList>
            <CommandEmpty>
              <span role="option" aria-disabled="true" aria-selected="false">
                No model has this name.
              </span>
            </CommandEmpty>
            {models.map((item) => (
              <CommandItem
                key={item}
                value={item}
                onSelect={() => {
                  pick(item)
                  setOpen(false)
                }}
              >
                <span className="flex-1 break-all">{modelName(item, agent)}</span>
                {item === model && <Check aria-label="Selected" className="size-4" />}
              </CommandItem>
            ))}
          </CommandList>
        </Command>
      </PopoverContent>
    </Popover>
  )
}
