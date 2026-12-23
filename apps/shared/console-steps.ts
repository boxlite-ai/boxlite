/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { z } from 'zod'
import { consolePages, onboardingInteractions } from './console-analytics'
import { RoutePath } from './console-routes'
import { ONBOARDING_USE_CASES } from './onboarding-use-cases'

const onboarding = z.literal('console_onboarding_step')
const welcome = { event: onboarding, surface: z.literal('welcome_dialog'), visit_kind: z.enum(['first', 'reminder']) }
const quickstart = { event: onboarding, surface: z.literal('quickstart') }
const button = z.literal('button')
const attempt = { attempt_id: z.uuidv4() }
const plan = z.enum(['payg', 'starter', 'starter_legacy', 'team', 'unknown'])
const trialPlan = z.enum(['starter', 'team', 'unknown'])
const cta = z.enum(['get_started', 'start_trial', 'add_card'])
const eligibility = z.enum(['loading', 'eligible', 'ineligible', 'error', 'not_applicable'])
const choice = z.enum(['default', 'explicit'])
const mode = z.enum(onboardingInteractions.quickstart_deploy_mode_selected.selections)
const language = z.enum(onboardingInteractions.quickstart_sdk_tab_selected.selections)
const template = z.enum(onboardingInteractions.quickstart_template_selected.selections)
const error = {
  error_stage: z.enum(['save', 'prepare', 'clipboard', 'create', 'wallet', 'checkout', 'resume']).optional(),
  error_kind: z.enum(['permission', 'timeout', 'network', 'other']).optional(),
}
const result = z.enum(['success', 'failed'])
const billing = {
  event: z.literal('console_billing_step'),
  entry: z.enum(['welcome', 'plans', 'direct', 'wallet', 'unknown']),
}
const click = { control: button, event: z.literal('console_control_click'), entry: billing.entry }
const plans = z.literal('billing_plans')
const change = z.literal('plan_change')
const details = {
  current_plan: plan,
  target_plan: plan,
  direction: z.enum(['subscribe', 'upgrade', 'downgrade']),
  offer: z.enum(['trial', 'standard', 'unknown']),
  card_state: z.enum(['bound', 'unbound', 'unknown']),
}
const planDetails = z.object(details)
const request = {
  ...billing,
  ...attempt,
  surface: z.enum(['welcome_dialog', 'wallet', 'plan_change', 'billing_return']),
  phase: z.enum(['initial', 'resume']),
  operation: z.enum(['add_card', 'change_plan']),
  ...planDetails.partial().shape,
}
const resume = { ...billing, ...attempt, surface: z.literal('billing_return'), ...details }

function step<A extends string, S extends z.ZodRawShape>(action: A, fields: S) {
  return z.strictObject({ action: z.literal(action), ...fields })
}

const steps = z.discriminatedUnion('action', [
  step('welcome_viewed', { ...welcome, exposure_source: z.enum(['opened', 'consent_granted']) }),
  step('welcome_offer_viewed', {
    ...welcome,
    cta,
    eligibility,
    offered_plans: z.array(trialPlan).max(3),
    default_plan: trialPlan.nullable(),
  }),
  step('welcome_use_case_changed', { ...welcome, selection: z.enum([...ONBOARDING_USE_CASES, 'none']) }),
  step('welcome_plan_selected', { ...welcome, target_plan: trialPlan, previous_plan: trialPlan }),
  step('welcome_cta_clicked', {
    ...welcome,
    cta,
    eligibility,
    has_use_case: z.boolean(),
    attempt_id: attempt.attempt_id.optional(),
    target_plan: trialPlan.optional(),
    choice_source: choice.optional(),
  }),
  step('welcome_dismissed', { ...welcome, cta, has_use_case: z.boolean() }),
  step('welcome_use_case_save_result', {
    ...welcome,
    trigger: z.enum(['cta', 'dismiss']),
    selection: z.enum(ONBOARDING_USE_CASES),
    result,
    ...error,
    ...attempt,
  }),
  step('quickstart_mode_viewed', { ...quickstart, mode, source: z.enum(['default', 'deep_link', 'switch']) }),
  step('quickstart_deploy_mode_selected', { ...quickstart, control: button, selection: mode, previous_mode: mode }),
  step('quickstart_sdk_tab_selected', { ...quickstart, control: z.literal('tab'), selection: language }),
  step('quickstart_template_selected', { ...quickstart, control: button, selection: template }),
  step('quickstart_template_create_click', { ...quickstart, control: button, template, ...attempt }),
  step('quickstart_prompt_prepared', { ...quickstart, control: button, ...attempt }),
  step('quickstart_prompt_copied', { ...quickstart, control: button, ...attempt }),
  step('quickstart_code_copied', { ...quickstart, control: button, ...attempt }),
  step('quickstart_prepare_result', {
    ...quickstart,
    result,
    input_kind: z.enum(['preset', 'custom', 'unknown']),
    ...attempt,
    ...error,
  }),
  step('quickstart_copy_result', {
    ...quickstart,
    mode: z.enum(['sdk_cli', 'prompt']),
    copy_target: z.enum(['install', 'code', 'key', 'prompt']),
    language: language.optional(),
    result: z.enum(['success', 'blocked', 'failed']),
    ...attempt,
    ...error,
  }),
  step('quickstart_create_result', {
    ...quickstart,
    template,
    result: z.enum(['accepted', 'failed']),
    ...attempt,
    ...error,
  }),
  step('plans_viewed', {
    ...billing,
    surface: plans,
    current_plan: plan,
    offered_plans: z.array(plan.exclude(['starter_legacy'])).max(4),
  }),
  step('select_plan', { ...click, surface: plans, ...details }),
  step('plan_change_viewed', {
    ...billing,
    surface: change,
    ...planDetails.partial().shape,
    state: z.enum(['ready', 'owner_only', 'already_queued', 'invalid', 'load_failed']),
  }),
  step('confirm_plan_change', { ...click, surface: change, ...details, ...attempt }),
  step('plan_change_cancelled', { ...billing, surface: change, ...details }),
  step('add_card_clicked', { ...billing, surface: z.literal('wallet'), entry: z.literal('wallet'), ...attempt }),
  step('billing_request_result', {
    ...request,
    result: z.enum(['redirect_required', 'accepted', 'scheduled', 'failed']),
    ...error,
  }),
  step('checkout_handoff', {
    ...request,
    delivery: z.enum(['same_tab', 'new_tab', 'popup_blocked', 'fallback_click']),
    pending_saved: z.enum(['yes', 'no', 'not_applicable']),
  }),
  step('plan_resume_started', resume),
  step('plan_resume_result', {
    ...resume,
    result: z.enum([
      'card_pending',
      'already_active',
      'accepted',
      'redirected_again',
      'failed',
      'expired_during_check',
    ]),
    ...error,
  }),
])

export type ConsoleStep = z.infer<typeof steps>

function validContext(page: RoutePath, s: ConsoleStep) {
  if (!consolePages.includes(page)) return false
  if (s.surface === 'quickstart' && page !== RoutePath.QUICKSTART) return false
  if (s.surface === 'plan_change' && page !== RoutePath.BILLING_PLAN_CHANGE) return false
  if (['wallet', 'billing_return', 'billing_plans'].includes(s.surface) && page !== RoutePath.BILLING) return false
  if (('error_stage' in s || 'error_kind' in s) && s.result !== 'failed' && s.result !== 'blocked') return false
  if ('result' in s && s.result === 'failed' && !s.error_stage) return false
  if (s.surface === 'billing_return' && s.entry === 'wallet') return false
  if ('error_stage' in s && s.error_stage) {
    switch (s.action) {
      case 'welcome_use_case_save_result':
        return s.error_stage === 'save'
      case 'quickstart_prepare_result':
        return s.error_stage === 'prepare'
      case 'quickstart_create_result':
        return s.error_stage === 'create'
      case 'quickstart_copy_result':
        if (s.error_stage !== 'clipboard') return false
        break
      case 'plan_resume_result':
        return s.error_stage === 'resume'
      case 'billing_request_result':
        if (
          s.phase === 'resume'
            ? s.error_stage !== 'resume'
            : s.error_stage !== 'checkout' && !(s.surface === 'plan_change' && s.error_stage === 'wallet')
        )
          return false
    }
  }
  if (s.action === 'plan_change_viewed' && s.state === 'ready') return planDetails.safeParse(s).success
  if (s.action === 'welcome_offer_viewed') {
    if (s.cta !== 'start_trial') return !s.offered_plans.length && s.default_plan === null
    return (
      s.eligibility === 'eligible' &&
      !!s.default_plan &&
      s.offered_plans.includes(s.default_plan) &&
      new Set(s.offered_plans).size === s.offered_plans.length
    )
  }
  if (s.action === 'welcome_cta_clicked') {
    const trial = s.cta === 'start_trial'
    if (trial && s.eligibility !== 'eligible') return false
    return (s.cta !== 'get_started') === !!s.attempt_id && trial === !!s.target_plan && trial === !!s.choice_source
  }
  if (s.action === 'quickstart_copy_result') {
    return (s.mode === 'sdk_cli') === !!s.language && (s.mode === 'prompt') === (s.copy_target === 'prompt')
  }
  if ('operation' in s) {
    if ((s.phase === 'resume') !== (s.surface === 'billing_return')) return false
    if (s.surface === 'welcome_dialog' && s.entry !== 'welcome') return false
    if (s.surface === 'wallet' && s.entry !== 'wallet') return false
    if (s.operation === 'change_plan') return s.surface !== 'wallet' && planDetails.safeParse(s).success
    if (s.action === 'billing_request_result' && !['redirect_required', 'failed'].includes(s.result)) return false
    return (
      (s.surface === 'wallet' || s.surface === 'welcome_dialog') &&
      !Object.keys(details).some((k) => Object.hasOwn(s, k))
    )
  }
  return true
}

export function parseConsoleStep(page: RoutePath, input: unknown) {
  const parsed = steps.safeParse(input)
  return parsed.success && validContext(page, parsed.data) ? parsed.data : undefined
}
