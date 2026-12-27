/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { Fragment, type CSSProperties, type ReactNode } from 'react'
import type { OrganizationPlan, Plan, PlanTrialEligibility } from '@/billing-api'
import { AsciiButton } from '@/components/ascii'
import { planCardCta } from '@/components/billing/planChange'
import { isLegacyStarter, PLAN_BENEFITS, PLAN_PRESENTATION, planTierIndex } from '@/components/billing/planBenefits'
import { BOXLITE_CONTACT_URL, BOXLITE_SUBSCRIPTION_DOCS_URL } from '@/constants/ExternalLinks'
import { RoutePath } from '@/enums/RoutePath'
import { generatePath, useNavigate } from 'react-router-dom'
import './PlanComparison.css'
import { subscriptionValue, formatUsageMultiple } from '@/lib/subscription-value'
import { trialDuration } from '@/lib/trial-offer'

const currency = (cents: number) =>
  new Intl.NumberFormat('en-US', {
    style: 'currency',
    currency: 'USD',
    minimumFractionDigits: 0,
    maximumFractionDigits: 2,
  }).format(cents / 100)
const CELL = 'border-b border-border px-3 py-2.5 text-left align-top font-normal'
const LABEL = `${CELL} sticky left-0 z-10 bg-background text-muted-foreground`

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
  return `${currency(cents)} included quota, then wallet`
}

function ComparisonRow({ label, children }: { label: string; children: ReactNode }) {
  return (
    <tr>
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
  const customHeader = (
    <th key="custom" scope="col" className={`${CELL} bg-background`}>
      <div className="flex flex-col items-start gap-3">
        <div className="text-em font-medium">Custom</div>

        <a
          href={BOXLITE_CONTACT_URL}
          target="_blank"
          rel="noopener noreferrer"
          className="inline-flex h-8 items-center justify-center rounded-control border border-border px-3 text-meta font-semibold hover:bg-control-hover"
        >
          Book a call ↗
        </a>
      </div>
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
        className="plan-comparison-scroll border-y border-border focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <table
          className="plan-comparison-table w-full table-fixed border-separate border-spacing-0 font-sans text-body"
          style={{ '--plan-table-width': `${180 + (columnCount - 1) * 188}px` } as CSSProperties}
        >
          <caption className="sr-only">Compare plan prices, resource limits and benefits</caption>
          <colgroup>
            <col className="w-[128px] sm:w-[180px]" />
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
              <th scope="col" className={`${LABEL} z-30 align-bottom`}>
                <span className="sr-only">Plan features</span>
              </th>
              {columns.map((plan) => {
                if (!plan) return customHeader
                const legacy = isLegacyStarter(plan)
                const index = planTierIndex(plan.name)
                const presentation = PLAN_PRESENTATION[index]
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
                    className={`${CELL} ${plan.id === currentId ? 'bg-selection shadow-[inset_0_2px_hsl(var(--primary))]' : 'bg-background'}`}
                  >
                    <div className="flex flex-col items-start gap-3">
                      <div className="flex w-full flex-wrap items-baseline justify-between gap-x-2 gap-y-1 text-em font-semibold [overflow-wrap:anywhere]">
                        <span>{legacy ? 'Starter (legacy)' : (presentation?.name ?? plan.name)}</span>
                        {index !== 0 && (
                          <span className="font-mono text-body font-normal tabular-nums text-muted-foreground">
                            {plan.priceMonthlyCents == null ? 'Custom' : `${currency(plan.priceMonthlyCents)}/mo`}
                          </span>
                        )}
                      </div>
                      <div className="flex min-h-8 w-full items-center gap-1.5">
                        {cta.kind === 'retired' ? null : !priceMatches && canManage && !cta.disabled ? (
                          <a
                            href={BOXLITE_CONTACT_URL}
                            target="_blank"
                            rel="noopener noreferrer"
                            className="inline-flex h-8 shrink-0 items-center justify-center rounded-control border border-border px-3 text-meta font-semibold hover:bg-control-hover"
                          >
                            Contact us ↗
                          </a>
                        ) : (
                          <AsciiButton
                            className={
                              cta.kind === 'current'
                                ? 'h-8 px-0 disabled:opacity-100 disabled:text-primary'
                                : 'h-8 px-2'
                            }
                            variant={cta.disabled ? 'quiet' : 'secondary'}
                            disabled={!canManage || cta.disabled}
                            data-console-action="select_plan"
                            onClick={() => navigate(generatePath(RoutePath.BILLING_PLAN_CHANGE, { planId: plan.id }))}
                          >
                            {canManage ? cta.label : 'Owner managed'}
                          </AsciiButton>
                        )}
                        {trialDuration && (
                          <span className="plan-trial-space">
                            <span className="plan-trial-ribbon" title={`Free Trial ${trialDuration}`}>
                              <span className="plan-trial-face">
                                Free Trial <span>{trialDuration}</span>
                              </span>
                            </span>
                          </span>
                        )}
                      </div>
                      {canManage && plan.id === currentId && subscriptionAction}
                    </div>
                  </th>
                )
              })}
            </tr>
          </thead>
          <tbody>
            <tr>
              <th
                colSpan={columnCount}
                className="border-b border-border bg-muted/20 px-4 py-2.5 text-left font-medium"
              >
                <span className="sticky left-4">Billing & allowances</span>
              </th>
            </tr>
            <ComparisonRow label="Usage funding">
              {columns.map((plan) =>
                !plan ? (
                  custom
                ) : (
                  <td key={plan.id} className={`${CELL} text-balance tracking-tight`}>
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
                  <td key={plan.id} className={CELL}>
                    {includedCents === null ? (
                      'Unlimited'
                    ) : includedCents != null ? (
                      currency(includedCents)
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
                <tr>
                  <th
                    colSpan={columnCount}
                    className="border-b border-border bg-muted/20 px-4 py-2.5 text-left font-medium"
                  >
                    <div className="sticky left-4 w-[calc(100vw-64px)] sm:w-auto sm:max-w-3xl">{group.title}</div>
                  </th>
                </tr>
                {group.rows.map((row) => (
                  <ComparisonRow key={row.label} label={row.label}>
                    {columns.map((plan) =>
                      !plan ? (
                        custom
                      ) : (
                        <td key={plan.id} className={CELL}>
                          {(isLegacyStarter(plan) && row.legacy
                            ? row.legacy
                            : row.values[planTierIndex(plan.name)]) ?? <UnspecifiedValue />}
                        </td>
                      ),
                    )}
                  </ComparisonRow>
                ))}
              </Fragment>
            ))}
          </tbody>
        </table>
      </div>
      <p className="mt-4 text-body text-muted-foreground">
        Monthly fees and included usage come from the current plan catalog. The effective cost assumes the full
        allowance is used; unused allowance expires. Additional usage is charged at PAYG rates.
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
