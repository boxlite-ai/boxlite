/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Button } from '@/components/ui/button'
import { Calendar } from '@/components/ui/calendar'
import { Input } from '@/components/ui/input'
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover'
import { cn } from '@/lib/utils'
import { format, subDays, subHours, subMinutes } from 'date-fns'
import { CalendarIcon } from '@/components/ui/icon'
import { forwardRef, useEffect, useId, useImperativeHandle, useState } from 'react'
import { DateRange } from 'react-day-picker'

// Simple configuration object
export interface QuickRangesConfig {
  minutes?: number[]
  hours?: number[]
  days?: number[]
  months?: number[]
  years?: number[]
}

const createTimeRangesFromConfig = (config: QuickRangesConfig) => {
  const ranges: Array<{ label: string; getRange: () => DateRange }> = []

  // Generate ranges from config
  for (const unit in config) {
    const values = config[unit as keyof QuickRangesConfig]
    if (!values || !Array.isArray(values)) continue

    values.forEach((value) => {
      const unitLabel = value === 1 ? unit.slice(0, -1) : unit // Remove 's' for singular
      ranges.push({
        label: `Last ${value} ${unitLabel}`,
        getRange: () => {
          const now = new Date()
          switch (unit) {
            case 'minutes':
              return { from: subMinutes(now, value), to: now }
            case 'hours':
              return { from: subHours(now, value), to: now }
            case 'days':
              return { from: subDays(now, value), to: now }
            case 'months':
              return { from: subDays(now, value * 30), to: now }
            case 'years':
              return { from: subDays(now, value * 365), to: now }
            default:
              return { from: now, to: now }
          }
        },
      })
    })
  }

  return ranges
}

export interface DateRangePickerProps {
  value?: DateRange
  onChange?: (range: DateRange) => void
  quickRangesEnabled?: boolean
  allowAllTime?: boolean
  quickRanges?: QuickRangesConfig
  className?: string
  timeSelection?: boolean
  disabled?: boolean
  defaultSelectedQuickRange?: string
  contentAlign?: 'start' | 'end'
}

export interface DateRangePickerRef {
  getCurrentRange: () => DateRange
}

function withTime(date: Date, time: string) {
  const [hours, minutes, seconds = 0] = time.split(':').map(Number)
  return new Date(date.getFullYear(), date.getMonth(), date.getDate(), hours, minutes, seconds)
}

export const DateRangePicker = forwardRef<DateRangePickerRef, DateRangePickerProps>(
  (
    {
      value,
      onChange,
      quickRangesEnabled = false,
      allowAllTime = false,
      quickRanges = {},
      className,
      timeSelection = true,
      disabled = false,
      defaultSelectedQuickRange,
      contentAlign = 'start',
    },
    ref,
  ) => {
    const [isOpen, setIsOpen] = useState(false)
    const [selectedQuickRange, setSelectedQuickRange] = useState<string | null>(defaultSelectedQuickRange ?? null)
    const [fromTime, setFromTime] = useState<string>('00:00:00')
    const [toTime, setToTime] = useState<string>('23:59:59')

    // Internal state to track the current selection for preview
    const [internalRange, setInternalRange] = useState<DateRange>(value || { from: undefined, to: undefined })
    const errorId = useId()
    const startDay = internalRange.from ?? new Date()
    const from = withTime(startDay, fromTime)
    const to = withTime(internalRange.to ?? startDay, toTime)
    const reversed = from > to

    // Expose methods to parent component
    useImperativeHandle(
      ref,
      () => ({
        getCurrentRange: (): DateRange => {
          // Always return fresh range for relative selections
          if (selectedQuickRange && selectedQuickRange !== 'All time') {
            const matchingRange = createTimeRangesFromConfig(quickRanges).find(
              (timeRange) => timeRange.label === selectedQuickRange,
            )
            if (matchingRange) {
              return matchingRange.getRange() // Fresh timestamps every time!
            }
          }
          // For custom ranges or "All time", return the current value
          return value || { from: undefined, to: undefined }
        },
      }),
      [selectedQuickRange, quickRanges, value],
    )

    // Reopen on the applied range. Closing without Apply discards the draft.
    useEffect(() => {
      if (!isOpen) return
      setInternalRange(value ?? { from: undefined })
      setFromTime(value?.from ? format(value.from, 'HH:mm:ss') : '00:00:00')
      setToTime(value?.to ? format(value.to, 'HH:mm:ss') : '23:59:59')
    }, [isOpen, value])

    const handleQuickRangeSelect = (range: DateRange, label: string) => {
      setSelectedQuickRange(label)
      setInternalRange(range) // Update internal state for preview
      onChange?.(range) // Notify parent immediately
      setIsOpen(false)
    }

    const formatDate = (date: Date) => format(date, timeSelection ? 'MMM dd, yyyy, HH:mm:ss' : 'MMM dd, yyyy')
    const label =
      selectedQuickRange ??
      (value?.from
        ? [formatDate(value.from), value.to && formatDate(value.to)].filter(Boolean).join(' – ')
        : 'Select date range')

    return (
      <Popover open={isOpen} onOpenChange={setIsOpen}>
        <PopoverTrigger asChild>
          <Button
            variant="outline"
            className={cn(
              'flex w-full justify-between text-left font-normal hover:bg-background',
              !value?.from && !selectedQuickRange && 'text-muted-foreground',
              className,
              disabled && 'opacity-50 cursor-not-allowed',
            )}
            disabled={disabled}
          >
            <div className="flex min-w-0 items-center gap-2 whitespace-normal">
              <CalendarIcon aria-hidden="true" className="size-4 shrink-0" />
              <span>{label}</span>
            </div>
          </Button>
        </PopoverTrigger>
        <PopoverContent
          align={contentAlign}
          aria-label="Date range"
          collisionPadding={8}
          className="max-h-[var(--radix-popover-content-available-height)] w-[19rem] max-w-[var(--radix-popover-content-available-width)] overflow-y-auto overscroll-contain p-0 sm:w-auto"
        >
          <div className="flex flex-col sm:flex-row">
            {quickRangesEnabled && (
              <div className="border-b p-2 sm:w-44 sm:border-b-0 sm:border-r">
                <div className="px-2 py-1 text-body font-medium">Quick ranges</div>
                <div className="grid max-h-28 grid-cols-2 gap-x-1 gap-y-0.5 overflow-y-auto sm:max-h-[25rem] sm:grid-cols-1 sm:gap-y-1">
                  {allowAllTime && (
                    <Button
                      type="button"
                      variant="ghost"
                      className="justify-start px-2 font-normal focus-visible:-outline-offset-2"
                      aria-pressed={selectedQuickRange === 'All time'}
                      onClick={() => handleQuickRangeSelect({ from: undefined, to: undefined }, 'All time')}
                    >
                      All time
                    </Button>
                  )}
                  {createTimeRangesFromConfig(quickRanges || {}).map((timeRange) => (
                    <Button
                      key={timeRange.label}
                      type="button"
                      variant="ghost"
                      className="justify-start px-2 font-normal focus-visible:-outline-offset-2"
                      aria-pressed={selectedQuickRange === timeRange.label}
                      onClick={() => handleQuickRangeSelect(timeRange.getRange(), timeRange.label)}
                    >
                      {timeRange.label}
                    </Button>
                  ))}
                </div>
              </div>
            )}

            <div className="flex flex-col gap-3 p-3 sm:w-72">
              <div className="text-body font-medium">Custom range</div>
              <div className="w-fit mx-auto">
                <Calendar
                  className="p-0"
                  mode="range"
                  selected={internalRange}
                  onSelect={(range) => setInternalRange(range ?? { from: undefined })}
                  numberOfMonths={1}
                  disabled={{ after: new Date() }}
                />
              </div>

              {timeSelection && (
                <div className="space-y-2">
                  <label className="grid grid-cols-[2.5rem_1fr] items-center gap-2 text-body font-medium">
                    From
                    <Input type="time" value={fromTime} onChange={(e) => setFromTime(e.target.value)} step="1" />
                  </label>
                  <label className="grid grid-cols-[2.5rem_1fr] items-center gap-2 text-body font-medium">
                    To
                    <Input
                      type="time"
                      value={toTime}
                      onChange={(e) => setToTime(e.target.value)}
                      step="1"
                      aria-invalid={reversed}
                      aria-describedby={reversed ? errorId : undefined}
                    />
                  </label>
                  {reversed && (
                    <p id={errorId} role="alert" className="text-meta text-foreground">
                      End time cannot be before start time.
                    </p>
                  )}
                </div>
              )}

              <div className="grid sm:flex sm:justify-end">
                <Button
                  type="button"
                  disabled={timeSelection && (!fromTime || !toTime || reversed)}
                  onClick={() => {
                    setSelectedQuickRange(null)
                    onChange?.({ from, to })
                    setIsOpen(false)
                  }}
                >
                  Apply time range
                </Button>
              </div>
            </div>
          </div>
        </PopoverContent>
      </Popover>
    )
  },
)
