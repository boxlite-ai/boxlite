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
    const [fromTime, setFromTime] = useState<string>('00:00:00')
    const [toTime, setToTime] = useState<string>('23:59:59')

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

    const handleTimeChange = (time: string, isFrom: boolean) => {
      if (isFrom) {
        setFromTime(time)
      } else {
        setToTime(time)
      }

      // Removed immediate application - only apply when button is clicked
      // Time changes are now stored in state but not sent to parent until Apply is clicked
    }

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
                  <Button
                    type="button"
                    variant="ghost"
                    className="justify-start px-2 font-normal focus-visible:-outline-offset-2"
                    aria-pressed={selectedQuickRange === 'All time'}
                    onClick={() => handleQuickRangeSelect({ from: undefined, to: undefined }, 'All time')}
                  >
                    All time
                  </Button>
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
                  onSelect={handleCustomRangeChange}
                  numberOfMonths={1}
                  disabled={{ after: new Date() }}
                />
              </div>

              {timeSelection && (
                <div className="space-y-2">
                  <label className="grid grid-cols-[2.5rem_1fr] items-center gap-2 text-body font-medium">
                    From
                    <Input
                      type="time"
                      value={fromTime}
                      onChange={(e) => handleTimeChange(e.target.value, true)}
                      step="1"
                    />
                  </label>
                  <label className="grid grid-cols-[2.5rem_1fr] items-center gap-2 text-body font-medium">
                    To
                    <Input
                      type="time"
                      value={toTime}
                      onChange={(e) => handleTimeChange(e.target.value, false)}
                      step="1"
                    />
                  </label>
                </div>
              )}

              <div className="grid sm:flex sm:justify-end">
                <Button
                  type="button"
                  onClick={() => {
                    const applyTimeToDate = (date: Date, timeStr: string) => {
                      const [hours, minutes, seconds] = timeStr.split(':').map((str) => parseInt(str, 10))
                      return new Date(date.getFullYear(), date.getMonth(), date.getDate(), hours, minutes, seconds || 0)
                    }
                    const finalRange: DateRange = {
                      from: applyTimeToDate(internalRange.from || new Date(), fromTime),
                      to: applyTimeToDate(internalRange.to || new Date(), toTime),
                    }
                    onChange?.(finalRange)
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
