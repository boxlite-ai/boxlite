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
import { forwardRef, useEffect, useImperativeHandle, useState } from 'react'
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

function atTime(selected: Date | undefined, time: string, today: Date) {
  if (!time) return undefined
  // An unchanged wall time may name the second occurrence of a repeated hour.
  if (selected && time === format(selected, 'HH:mm:ss')) return selected
  const date = selected ?? today
  const [hours, minutes, seconds = 0] = time.split(':').map(Number)
  return new Date(date.getFullYear(), date.getMonth(), date.getDate(), hours, minutes, seconds)
}

export const DateRangePicker = forwardRef<DateRangePickerRef, DateRangePickerProps>(
  (
    {
      value,
      onChange,
      quickRangesEnabled = false,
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
    const [fromTime, setFromTime] = useState(() =>
      !defaultSelectedQuickRange && value?.from ? format(value.from, 'HH:mm:ss') : '00:00:00',
    )
    const [toTime, setToTime] = useState(() =>
      !defaultSelectedQuickRange && value?.to ? format(value.to, 'HH:mm:ss') : '23:59:59',
    )

    // Internal state to track the current selection for preview
    const [internalRange, setInternalRange] = useState<DateRange>(value || { from: undefined, to: undefined })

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

    // Sync internal state when parent value changes
    useEffect(() => {
      setInternalRange(value || { from: undefined, to: undefined })
    }, [value])

    const handleQuickRangeSelect = (range: DateRange, label: string) => {
      setSelectedQuickRange(label)
      setInternalRange(range) // Update internal state for preview
      onChange?.(range) // Notify parent immediately
      setIsOpen(false)
    }

    const handleCustomRangeChange = (range: DateRange | undefined) => {
      if (range) {
        setSelectedQuickRange(null) // Clear quick range when using custom
        setInternalRange(range) // Update internal state for preview
        // Removed onChange call - only apply when button is clicked
      }
    }

    const today = new Date()
    const from = atTime(internalRange.from, fromTime, today)
    const to = atTime(internalRange.to, toTime, today)
    const validRange = !!from && !!to && from <= to

    const formatRange = (range: DateRange) => {
      // If a quick range is selected, show its label
      if (selectedQuickRange) return selectedQuickRange

      // Check if this is "All time" (no date restriction)
      if (!range.from && !range.to) return 'Select date range'

      // Helper function to format a date with or without time
      const formatDate = (date: Date) => {
        if (timeSelection) {
          return `${format(date, 'MMM dd, yyyy')}, ${fromTime}`
        }
        return format(date, 'MMM dd, yyyy')
      }

      // Show custom date range with or without time
      if (range.from && range.to) {
        if (timeSelection) {
          // For custom ranges with time, show the actual time that will be applied
          return `${format(range.from, 'MMM dd, yyyy')}, ${fromTime} - ${format(range.to, 'MMM dd, yyyy')}, ${toTime}`
        }
        return `${format(range.from, 'MMM dd, yyyy')} - ${format(range.to, 'MMM dd, yyyy')}`
      } else if (range.from) {
        return `${formatDate(range.from)} - ...`
      }

      return 'Select date range'
    }

    return (
      <Popover open={isOpen} onOpenChange={setIsOpen}>
        <PopoverTrigger asChild>
          <Button
            variant="outline"
            className={cn(
              'flex w-full justify-between text-left font-normal hover:bg-background',
              !internalRange?.from && 'text-muted-foreground',
              className,
              disabled && 'opacity-50 cursor-not-allowed',
            )}
            disabled={disabled}
          >
            <div className="flex items-center gap-2">
              <CalendarIcon className="h-4 w-4" />
              {internalRange?.from ? formatRange(internalRange) : <span>Select date range</span>}
            </div>
          </Button>
        </PopoverTrigger>
        <PopoverContent
          className="w-auto max-w-[calc(100vw-1rem)] max-h-[var(--radix-popover-content-available-height)] overflow-y-auto p-0"
          align={contentAlign}
        >
          <div className="flex flex-col sm:flex-row">
            {/* Quick ranges panel */}
            {quickRangesEnabled && (
              <div className="w-full border-b p-3 sm:w-64 sm:border-b-0 sm:border-r sm:p-4">
                <div className="text-body font-medium mb-3 text-center">Quick ranges</div>
                <div className="space-y-1 max-h-32 sm:max-h-[400px] overflow-y-auto overflow-x-hidden [&::-webkit-scrollbar]:w-2 [&::-webkit-scrollbar-track]:bg-transparent [&::-webkit-scrollbar-thumb]:bg-muted-foreground/20 [&::-webkit-scrollbar-thumb]:rounded-full">
                  <button
                    className={cn(
                      'w-full text-left px-3 py-2 text-body rounded-md transition-colors',
                      selectedQuickRange === 'All time' ? 'bg-primary text-primary-foreground' : 'hover:bg-muted',
                    )}
                    onClick={() => handleQuickRangeSelect({ from: undefined, to: undefined }, 'All time')}
                  >
                    All time
                  </button>
                  {createTimeRangesFromConfig(quickRanges || {}).map((timeRange) => (
                    <button
                      key={timeRange.label}
                      className={cn(
                        'w-full text-left px-3 py-2 text-body rounded-md transition-colors',
                        selectedQuickRange === timeRange.label
                          ? 'bg-primary text-primary-foreground'
                          : 'hover:bg-muted',
                      )}
                      onClick={() => handleQuickRangeSelect(timeRange.getRange(), timeRange.label)}
                    >
                      {timeRange.label}
                    </button>
                  ))}
                </div>
              </div>
            )}

            {/* Custom range panel */}
            <div className="w-auto p-4">
              <h3 className="font-semibold text-body mb-3 text-center">Custom range</h3>
              {/* <p className="text-meta text-muted-foreground mb-4">
              Click and drag to select a date range, or click two dates
            </p> */}

              <div className="w-fit mx-auto">
                <Calendar
                  mode="range"
                  selected={internalRange}
                  onSelect={handleCustomRangeChange}
                  numberOfMonths={1}
                  disabled={{ after: new Date() }}
                />
              </div>

              {/* Time selection */}
              {timeSelection && (
                <div className="mt-3">
                  <div className="space-y-3">
                    <div className="flex items-center gap-3">
                      <label className="w-8 text-body font-medium text-foreground text-left">From</label>
                      <Input
                        type="time"
                        aria-label="From"
                        value={fromTime}
                        onChange={(e) => setFromTime(e.target.value)}
                        step="1"
                        className="w-2/3"
                      />
                    </div>
                    <div className="flex items-center gap-3">
                      <label className="w-8 text-body font-medium text-foreground text-left">To</label>
                      <Input
                        type="time"
                        aria-label="To"
                        value={toTime}
                        onChange={(e) => setToTime(e.target.value)}
                        step="1"
                        className="w-2/3"
                      />
                    </div>
                  </div>
                </div>
              )}

              {!validRange && (
                <p className="mt-2 text-meta text-destructive-foreground" role="status">
                  {!fromTime || !toTime ? 'Enter both times.' : 'End must be at or after start.'}
                </p>
              )}
              <div className="flex justify-center mt-4">
                <Button
                  variant="default"
                  size="sm"
                  className="w-auto px-4"
                  disabled={!validRange}
                  onClick={() => {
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
