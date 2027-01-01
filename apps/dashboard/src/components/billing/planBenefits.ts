/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import type { Plan } from '@/billing-api'

export function isLegacyStarter(plan: Plan): boolean {
  return plan.name.toLowerCase().replace(/\s/g, '') === 'starter(legacy)'
}

type BenefitRow =
  | { label: string; legacy?: string; values: readonly [string | null, string | null, string | null] }
  | { label: string; value: (plan: Plan) => string | null }
type BenefitGroup = { title: string; rows: BenefitRow[] }

export const TOTAL_BOXES_LABEL = 'Total Boxes (including stopped)'

// Creation counts held Boxes, even though Commerce calls this field concurrencyLimit.
export function totalBoxes({ concurrencyLimit: limit }: Plan): string | null {
  if (limit === null) return 'Unlimited'
  return Number.isSafeInteger(limit) && limit >= 0 ? limit.toLocaleString('en-US') : null
}

export function benefitValue(row: BenefitRow, plan: Plan) {
  if ('value' in row) return row.value(plan)
  return isLegacyStarter(plan) && row.legacy ? row.legacy : row.values[planTierIndex(plan.name)]
}

export const PLAN_PRESENTATION = [
  { name: 'Pay as you go', priceCents: 0 },
  { name: 'Starter', priceCents: 1000 },
  { name: 'Team', priceCents: 10000 },
] as const

// Match benefit rows by catalog name regardless of display order.
export function planTierIndex(name: string): number {
  switch (name.toLowerCase().replace(/[\s_-]/g, '')) {
    case 'nosubscription':
    case 'free':
    case 'payg':
    case 'payasyougo':
      return 0
    case 'starter(legacy)':
    case 'starter':
      return 1
    case 'team':
      return 2
    default:
      return -1
  }
}

export const PLAN_BOX_LIMITS = [
  { cpu: 1, memory: 2, disk: 10 },
  { cpu: 2, memory: 4, disk: 20 },
  { cpu: 16, memory: 32, disk: 100 },
] as const

export const PLAN_BENEFITS: BenefitGroup[] = [
  {
    title: 'Resource limits',
    rows: [
      { label: TOTAL_BOXES_LABEL, value: totalBoxes },
      {
        label: 'Published Box size',
        values: PLAN_BOX_LIMITS.map(({ cpu, memory, disk }) => `${cpu}C · ${memory}G · ${disk}G`) as [
          string,
          string,
          string,
        ],
      },
      { label: 'Published running count', legacy: '4', values: ['2', '80', '1,000'] },
    ],
  },
  {
    title: 'Data retention when overdue',
    rows: [
      {
        label: 'Retention reference point',
        values: ['Payment becomes overdue', 'Subscription ends', 'Subscription ends'],
      },
      { label: 'Maximum time after that point', values: ['24 hours', '48 hours', '72 hours'] },
    ],
  },
  {
    title: 'Development & networking',
    rows: [
      { label: 'Public access', values: ['URL for every Box', 'URL for every Box', 'URL for every Box'] },
      { label: 'CI projects', values: [null, 'Unlimited', 'Unlimited'] },
      { label: 'CI runners', values: [null, 'Share the total Box limit', 'Share the total Box limit'] },
      { label: 'Managed domains', values: ['0', '1', '5'] },
      { label: 'Bring your own domains', values: ['0', '0', '10'] },
      { label: 'Disk read/write bandwidth', values: [null, null, 'Higher bandwidth'] },
      { label: 'Network ingress/egress', values: [null, null, 'Higher bandwidth'] },
    ],
  },
  {
    title: 'Storage, images & virtualization',
    rows: [
      { label: 'Volumes', values: [null, null, 'Included'] },
      { label: 'High-performance volumes', values: [null, null, 'Improved POSIX compatibility'] },
      { label: 'Hosted custom images', values: [null, null, '20'] },
      { label: 'Image warm-up size', values: [null, null, 'Up to 100G'] },
      { label: 'Nested virtualization', values: [null, null, 'Included'] },
      { label: 'Docker in Box', values: [null, null, 'Included'] },
      { label: 'Docker Swarm', values: [null, null, 'Included'] },
    ],
  },
  {
    title: 'Observability & management',
    rows: [
      { label: 'Hosted secrets', values: ['2', '5', 'Unlimited'] },
      { label: 'Box usage dashboard', values: ['Included', 'Included', 'Included'] },
      { label: 'Log retention', values: ['Included', 'Included', 'Included'] },
      { label: 'Real-time log export', values: [null, null, 'Included'] },
      { label: 'Organization members', values: [null, null, '20'] },
    ],
  },
  {
    title: 'Coming soon',
    rows: [
      { label: 'API key usage limits', values: [null, null, 'Coming soon'] },
      { label: 'Enterprise SSO', values: [null, null, 'Coming soon'] },
    ],
  },
]
