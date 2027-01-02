/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { Fragment, useLayoutEffect, useRef, useState, type CSSProperties, type ReactNode } from 'react'
import type { OrganizationPlan, Plan, PlanTrialEligibility } from '@/billing-api'
import { AsciiButton } from '@/components/ascii'
import { Button } from '@/components/ui/button'
import {
  Building2,
  Check,
  CheckCircle2,
  ChevronLeft,
  ChevronRight,
  Clock,
  Layers,
  Users,
  Wallet,
} from '@/components/ui/icon'
import { planCardCta } from '@/components/billing/planChange'
import {
  benefitValue,
  isLegacyStarter,
  PLAN_BENEFITS,
  PLAN_PRESENTATION,
  planTierIndex,
} from '@/components/billing/planBenefits'
import { BOXLITE_CONTACT_URL, BOXLITE_SUBSCRIPTION_DOCS_URL } from '@/constants/ExternalLinks'
import { RoutePath } from '@/enums/RoutePath'
import { generatePath, useNavigate } from 'react-router-dom'
import './PlanComparison.css'
import { subscriptionValue, formatUsageMultiple } from '@/lib/subscription-value'
import { trialDuration } from '@/lib/trial-offer'
import { formatPlanAmount } from '@/lib/utils'

const CELL = 'border-b border-border px-3 py-2.5 text-left align-middle'
const LABEL = `${CELL} sticky left-0 z-10 bg-background font-normal text-muted-foreground`
const PLAN_ICONS = [Wallet, Layers, Users]

function PlanNavigation({ count, current }: { count: number; current: number }) {
  const corner = useRef<HTMLTableCellElement>(null)
  const [range, setRange] = useState({ first: 1, last: count, width: 0 })

  useLayoutEffect(() => {
    const region = corner.current?.closest<HTMLElement>('.plan-comparison-scroll')
    const column = corner.current?.nextElementSibling
    if (!region || !column) return

    const measure = () => {
      const width = column.getBoundingClientRect().width
      if (!width) return
      const hidden = Math.round((region.scrollWidth - region.clientWidth) / width)
      const offset = Math.max(0, Math.min(hidden, Math.round(region.scrollLeft / width)))
      const first = offset + 1
      const last = count - hidden + offset
      setRange((prev) =>
        prev.first === first && prev.last === last && prev.width === width ? prev : { first, last, width },
      )
    }

    // PlansSection waits for owner data. Reveal the current plan only if it starts offscreen.
    const width = column.getBoundingClientRect().width
    region.scrollLeft = Math.max(0, region.scrollWidth - region.clientWidth - (count - current - 1) * width)
    measure()
    const observer = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(measure) : null
    observer?.observe(region)
    region.addEventListener('scroll', measure)
    return () => {
      observer?.disconnect()
      region.removeEventListener('scroll', measure)
    }
  }, [count, current])

  function step(direction: -1 | 1) {
    const region = corner.current?.closest<HTMLElement>('.plan-comparison-scroll')
    const first = range.first + direction
    const last = range.last + direction
    if (!region || first < 1 || last > count) return
    region.scrollLeft = (first - 1) * range.width
    setRange({ first, last, width: range.width })
  }

  return (
    <th scope="col" ref={corner} className={`${LABEL} z-30`}>
      {range.first === 1 && range.last === count ? (
        <>
          <div className="text-em font-semibold text-foreground">Compare plans</div>
          <div className="mt-1 text-meta">Prices in USD</div>
        </>
      ) : (
        <div className="flex flex-col items-center gap-2">
          <span aria-live="polite" className="text-meta font-medium tabular-nums">
            {range.first === range.last ? range.first : `${range.first}–${range.last}`} of {count}
          </span>
          <div className="flex gap-1">
            <Button
              variant="outline"
              size="icon"
              aria-label="Previous plan"
              aria-disabled={range.first === 1}
              onClick={() => step(-1)}
            >
              <ChevronLeft aria-hidden="true" />
            </Button>
            <Button
              variant="outline"
              size="icon"
              aria-label="Next plan"
              aria-disabled={range.last === count}
              onClick={() => step(1)}
            >
              <ChevronRight aria-hidden="true" />
            </Button>
          </div>
        </div>
      )}
    </th>
  )
}

function FeatureGroup({ title, count }: { title: string; count: number }) {
  return (
    <tr>
      <th colSpan={count} className="border-b border-border bg-muted px-3 py-2.5 text-left font-semibold">
        <span className="sticky left-3 inline-block max-w-[calc(100cqw-24px)]">{title}</span>
      </th>
    </tr>
  )
}

function UnspecifiedValue() {
  return (
    <>
      <span aria-hidden="true" className="text-muted-foreground">
        —
      </span>
      <span className="sr-only">Not specified</span>
    </>
  )
}

function UsageFunding({ plan }: { plan: Plan }) {
  const tier = planTierIndex(plan.name)
  if (tier === 0) return 'Usage charged to your wallet'
  if (tier !== 1 && tier !== 2) return <UnspecifiedValue />
  const cents = plan.includedQuotaCents
  if (cents === null) return 'Unlimited'
  if (!Number.isSafeInteger(cents) || cents < 0) return <UnspecifiedValue />
  return `${formatPlanAmount(cents)} included quota, then wallet`
}

function ComparisonRow({ label, children }: { label: string; children: ReactNode }) {
  return (
    <tr className="hover:bg-muted/40">
      <th scope="row" className={LABEL}>
        {label}
      </th>
      {children}
    </tr>
  )
}

/** Show documented plans; permit self-serve switching only when the catalogue price matches. */
export function PlanComparison({
  plans,
  organizationPlan,
  canManage = true,
  subscriptionAction,
  trialOffers,
  checkingTrials = false,
}: {
  plans: Plan[]
  organizationPlan?: OrganizationPlan | null
  canManage?: boolean
  subscriptionAction?: ReactNode
  trialOffers?: PlanTrialEligibility[]
  checkingTrials?: boolean
}) {
  const navigate = useNavigate()
  // No live subscription is wallet-funded PAYG, as in the account Overview.
  const currentId =
    organizationPlan && organizationPlan.status !== 'canceled'
      ? organizationPlan.planId
      : canManage
        ? plans.find((plan) => planTierIndex(plan.name) === 0 && plan.priceMonthlyCents === 0)?.id
        : undefined
  const currentPriceCents = plans.find((plan) => plan.id === currentId)?.priceMonthlyCents ?? null
  const columns = [...plans.filter((plan) => !isLegacyStarter(plan)), null, ...plans.filter(isLegacyStarter)]
  const columnCount = columns.length + 1
  const currentColumn = columns.findIndex((plan) => plan && plan.id === currentId)
  const customHeader = (
    <th key="custom" scope="col" className={`${CELL} bg-background font-normal`}>
      <div className="plan-name">
        <Building2 aria-hidden="true" />
        Custom
      </div>
      <div className="plan-price text-em">By agreement</div>
      <p className="mb-3 text-meta text-muted-foreground">Tailored limits</p>
      <Button asChild variant="outline" className="w-full">
        <a href={BOXLITE_CONTACT_URL} target="_blank" rel="noopener noreferrer" aria-label="Book a call about Custom">
          Book a call ↗
        </a>
      </Button>
    </th>
  )
  const custom = (
    <td key="custom" className={`${CELL} text-muted-foreground`}>
      By agreement
    </td>
  )
  const durations = new Map<string, string | null>()
  for (const offer of trialOffers ?? []) {
    const duration = trialDuration(offer)
    if (duration) durations.set(offer.name, duration)
    else if (offer.eligible === false) durations.set(offer.name, null)
  }

  function trialDetails(name: string) {
    if (checkingTrials) return 'Checking eligibility…'
    const duration = durations.get(name)
    if (duration === null) return 'Not eligible'
    if (!duration) return <UnspecifiedValue />
    return <>{duration.toLowerCase()} · card verification required</>
  }

  if (!plans.length) {
    return (
      <div className="border border-border p-6 text-body">
        <p>No plans are available right now.</p>
        <a
          className="resource-guide-link mt-2 inline-block"
          href={BOXLITE_CONTACT_URL}
          target="_blank"
          rel="noopener noreferrer"
        >
          Contact us ↗
        </a>
      </div>
    )
  }

  return (
    <div>
      <div
        role="region"
        aria-label="Plan comparison"
        tabIndex={0}
        className="plan-comparison-scroll border-t border-border focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <table
          className="plan-comparison-table w-full table-fixed border-separate border-spacing-0 font-sans text-body tabular-nums"
          style={{ '--plan-count': columns.length } as CSSProperties}
        >
          <caption className="sr-only">Compare plan prices, resource limits and benefits</caption>
          <colgroup>
            <col className="w-[var(--feature-width)]" />
            {columns.map((plan) =>
              !plan ? (
                <col key="custom" />
              ) : (
                <col key={plan.id} className={plan.id === currentId ? 'bg-selection/40' : undefined} />
              ),
            )}
          </colgroup>
          <thead className="sticky top-0 z-20 bg-background">
            <tr>
              <PlanNavigation count={columns.length} current={currentColumn} />
              {columns.map((plan) => {
                if (!plan) return customHeader
                const legacy = isLegacyStarter(plan)
                const index = planTierIndex(plan.name)
                const presentation = PLAN_PRESENTATION[index]
                const name = legacy ? 'Starter (legacy)' : (presentation?.name ?? plan.name)
                const Icon = legacy ? Clock : (PLAN_ICONS[index] ?? Layers)
                const trialDuration = !legacy && durations.get(plan.name)
                const priceMatches = legacy || !presentation || plan.priceMonthlyCents === presentation.priceCents
                const cta =
                  plan.id === currentId
                    ? { kind: 'current' as const, label: 'Current plan', disabled: true }
                    : planCardCta({ plan, organizationPlan, currentPriceCents })
                return (
                  <th
                    scope="col"
                    key={plan.id}
                    className={`${CELL} font-normal ${plan.id === currentId ? 'bg-selection shadow-[inset_0_3px_hsl(var(--primary))]' : 'bg-background'}`}
                  >
                    <div className="plan-name">
                      <Icon aria-hidden="true" />
                      <span>{name}</span>
                    </div>
                    <div className="plan-price text-em">
                      {index === 0 ? (
                        'Metered usage'
                      ) : plan.priceMonthlyCents == null ? (
                        'Custom'
                      ) : (
                        <>
                          <span className="text-page font-semibold">{formatPlanAmount(plan.priceMonthlyCents)}</span>
                          <span className="text-body text-muted-foreground">/mo</span>
                        </>
                      )}
                    </div>
                    <p className="mb-3 min-h-[18px] text-meta font-medium text-primary">
                      {index === 0 && 'Wallet funded'}
                      {!legacy &&
                        index > 0 &&
                        plan.includedQuotaCents != null &&
                        plan.includedQuotaCents > 0 &&
                        `${formatPlanAmount(plan.includedQuotaCents)} included usage`}
                    </p>
                    <div className="flex flex-wrap items-center gap-1">
                      {cta.kind === 'retired' ? null : !priceMatches && canManage && !cta.disabled ? (
                        <Button asChild variant="outline" className="px-2">
                          <a
                            href={BOXLITE_CONTACT_URL}
                            target="_blank"
                            rel="noopener noreferrer"
                            aria-label={`Contact us about ${name}`}
                          >
                            Contact us ↗
                          </a>
                        </Button>
                      ) : (
                        <AsciiButton
                          aria-label={
                            canManage && !cta.disabled
                              ? `${cta.kind === 'upgrade' ? 'Upgrade' : 'Downgrade'} to ${name}`
                              : undefined
                          }
                          className={
                            cta.kind === 'current'
                              ? 'px-0 disabled:opacity-100 disabled:text-primary'
                              : 'w-full px-2 disabled:opacity-100'
                          }
                          variant={
                            !canManage || cta.disabled ? 'quiet' : cta.kind === 'upgrade' ? 'primary' : 'secondary'
                          }
                          disabled={!canManage || cta.disabled}
                          data-console-action="select_plan"
                          onClick={() => navigate(generatePath(RoutePath.BILLING_PLAN_CHANGE, { planId: plan.id }))}
                        >
                          {cta.kind === 'current' && <CheckCircle2 aria-hidden="true" />}
                          {canManage ? cta.label : 'Owner managed'}
                        </AsciiButton>
                      )}
                      {trialDuration && (
                        <span className="plan-trial-ribbon">
                          Free Trial <span>{trialDuration}</span>
                        </span>
                      )}
                    </div>
                    {canManage && plan.id === currentId && subscriptionAction}
                  </th>
                )
              })}
            </tr>
          </thead>
          <tbody>
            <FeatureGroup title="Billing & allowances" count={columnCount} />
            <ComparisonRow label="Usage funding">
              {columns.map((plan) =>
                !plan ? (
                  custom
                ) : (
                  <td key={plan.id} className={`${CELL} text-balance`}>
                    <UsageFunding plan={plan} />
                  </td>
                ),
              )}
            </ComparisonRow>
            <ComparisonRow label="Included usage value">
              {columns.map((plan) => {
                if (!plan) return custom
                const includedCents = plan.includedQuotaCents
                return (
                  <td key={plan.id} className={`${CELL} text-em font-semibold`}>
                    {includedCents === null ? (
                      'Unlimited'
                    ) : includedCents != null ? (
                      formatPlanAmount(includedCents)
                    ) : (
                      <UnspecifiedValue />
                    )}
                  </td>
                )
              })}
            </ComparisonRow>
            <ComparisonRow label="Usage per dollar">
              {columns.map((plan) => {
                if (!plan) return custom
                const value = subscriptionValue(plan)
                return (
                  <td key={plan.id} className={CELL}>
                    {value ? `${formatUsageMultiple(value.usageMultiple)}× PAYG` : <UnspecifiedValue />}
                  </td>
                )
              })}
            </ComparisonRow>
            <ComparisonRow label="Trial eligibility">
              {columns.map((plan) =>
                !plan ? (
                  <td key="custom" className={`${CELL} text-muted-foreground`}>
                    {trialDetails('Enterprise')}
                  </td>
                ) : (
                  <td key={plan.id} className={CELL}>
                    {isLegacyStarter(plan) ? 'Not eligible' : trialDetails(plan.name)}
                  </td>
                ),
              )}
            </ComparisonRow>
            {PLAN_BENEFITS.map((group) => (
              <Fragment key={group.title}>
                <FeatureGroup title={group.title} count={columnCount} />
                {group.rows.map((row) => (
                  <ComparisonRow key={row.label} label={row.label}>
                    {columns.map((plan) => {
                      if (!plan) return custom
                      const value = benefitValue(row, plan)
                      return (
                        <td key={plan.id} className={CELL}>
                          {value === 'Included' && (
                            <Check aria-hidden="true" className="mr-1.5 inline size-4 text-primary" />
                          )}
                          {value ?? <UnspecifiedValue />}
                        </td>
                      )
                    })}
                  </ComparisonRow>
                ))}
              </Fragment>
            ))}
          </tbody>
        </table>
      </div>
      <p className="mt-4 text-body text-muted-foreground">
        Usage per dollar assumes you use the full allowance. Unused allowance expires. Extra usage is charged at
        pay-as-you-go rates.
      </p>
      <a
        href={BOXLITE_SUBSCRIPTION_DOCS_URL}
        target="_blank"
        rel="noopener noreferrer"
        className="resource-guide-link mt-4 inline-block text-body"
      >
        Subscription docs ↗
      </a>
    </div>
  )
}
