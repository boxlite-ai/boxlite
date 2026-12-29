import { applyDecorators, BadRequestException } from '@nestjs/common'
import { IsNumber, Min, ValidateBy } from 'class-validator'

export const MIN_CPU_PER_BOX = 0.125

function hasCpuPrecision(value: number): boolean {
  return Math.round(value * 1000) / 1000 === value
}

export function assertCpuAllocation(value: number): void {
  if (!Number.isFinite(value) || value < MIN_CPU_PER_BOX || !hasCpuPrecision(value)) {
    throw new BadRequestException('cpu must be at least 0.125, in increments of 0.001 cores')
  }
}

export function CpuAllocation(): PropertyDecorator {
  return applyDecorators(
    IsNumber(),
    Min(MIN_CPU_PER_BOX),
    ValidateBy({
      name: 'cpuPrecision',
      validator: {
        validate: hasCpuPrecision,
        defaultMessage: () => 'CPU allocation must be a multiple of 0.001 cores',
      },
    }),
  )
}
