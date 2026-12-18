// @vitest-environment jsdom
import { act, useEffect } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { onlineManager, QueryClient, QueryClientProvider, useQuery, useQueryClient } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom'
import { ErrorBoundary } from 'react-error-boundary'
import { afterEach, assert, beforeEach, describe, expect, it, vi } from 'vitest'
import { RegistrationEmailError, RegistrationError } from '@/api/errors'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { RegistrationGate } from '../RegistrationGate'
import { ErrorBoundaryFallback } from '../ErrorBoundaryFallback'

const api = vi.hoisted(() => ({ userApi: { getAuthenticatedUser: vi.fn() }, register: vi.fn() }))
const widgetMount = vi.hoisted(() => vi.fn())
const auth = vi.hoisted(() => ({ user: { profile: { sub: 'auth0|user' } } }))
const config = vi.hoisted(() => ({ turnstileEnabled: true }))
const businessMount = vi.fn()
const businessUnmount = vi.fn()
vi.mock('@/hooks/useApi', () => ({ useApi: () => api }))
const legal = {
  tosVersion: '2026-11-17',
  privacyVersion: '2026-10-10',
  tosUrl: 'https://example.com/terms',
  privacyUrl: 'https://example.com/privacy',
}
const widgetConfig = { turnstile: { sitekey: 'sitekey', action: 'signup' } }
vi.mock('@/hooks/useConfig', () => ({
  useConfig: () => useQueryClient().getQueryData(queryKeys.config.all) ?? (config.turnstileEnabled ? widgetConfig : {}),
}))
vi.mock('react-oidc-context', () => ({ useAuth: () => auth }))
vi.mock('../Turnstile', () => ({
  Turnstile: ({ onToken }: { onToken: (value: string | null) => void }) => {
    useEffect(() => {
      widgetMount()
    }, [])
    return <button onClick={() => onToken(`token-${widgetMount.mock.calls.length}`)}>Complete challenge</button>
  },
}))

function Business() {
  const location = useLocation()
  useEffect(() => {
    businessMount()
    return () => businessUnmount()
  }, [])
  return <p>Business at {location.pathname + location.search + location.hash}</p>
}

const required = () => new RegistrationError('Complete registration to continue', 'registration_required')
const userResponse = { data: { id: 'auth0|user', name: 'User' } }
let root: Root
let client: QueryClient

beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  vi.clearAllMocks()
  auth.user.profile.sub = 'auth0|user'
  config.turnstileEnabled = true
  onlineManager.setOnline(true)
  api.register.mockReset()
  api.userApi.getAuthenticatedUser.mockReset().mockRejectedValue(required())
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } })
  const host = document.createElement('div')
  document.body.appendChild(host)
  root = createRoot(host)
})
afterEach(() => {
  act(() => root.unmount())
  client.clear()
  onlineManager.setOnline(true)
  document.body.innerHTML = ''
  vi.useRealTimers()
})

async function flush() {
  await act(async () => {
    if (vi.isFakeTimers()) await vi.advanceTimersByTimeAsync(0)
    else await new Promise((resolve) => setTimeout(resolve, 0))
  })
}
function CachedConfig({ fetchConfig }: { fetchConfig: () => Promise<unknown> }) {
  useQuery({ queryKey: queryKeys.config.all, queryFn: fetchConfig, initialData: {}, staleTime: Infinity })
  return null
}

async function render(input?: string | (() => Promise<unknown>), configLoader?: () => Promise<unknown>) {
  const fetchConfig = typeof input === 'function' ? input : configLoader
  await act(async () => {
    root.render(
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[typeof input === 'string' ? input : '/dashboard/boxes?template=python']}>
          {fetchConfig && <CachedConfig fetchConfig={fetchConfig} />}
          <Routes>
            <Route path="/logout" element={<p>Sign-out route</p>} />
            <Route
              path="*"
              element={
                <ErrorBoundary FallbackComponent={ErrorBoundaryFallback}>
                  <RegistrationGate key={auth.user.profile.sub}>
                    <Business />
                  </RegistrationGate>
                </ErrorBoundary>
              }
            />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>,
    )
  })
  await flush()
  if (fetchConfig) await flush()
}
function button(text: string) {
  const found = [...document.querySelectorAll<HTMLButtonElement>('button')].find((node) => node.textContent === text)
  assert.isDefined(found, `button: ${text}`)
  return found
}
function consentCheckbox() {
  const checkbox = document.querySelector<HTMLButtonElement>('[role="checkbox"]')
  assert.isNotNull(checkbox, 'Expected the registration consent checkbox')
  return checkbox
}
async function click(text: string) {
  await act(async () => {
    button(text).click()
  })
  await flush()
}

describe('RegistrationGate', () => {
  it('checks an invited account before mounting business even without Turnstile', async () => {
    config.turnstileEnabled = false
    let resolve!: (value: typeof userResponse) => void
    api.userApi.getAuthenticatedUser.mockReturnValue(
      new Promise((done) => {
        resolve = done
      }),
    )
    await render('/dashboard/boxes?template=python&referral-code=7KMNP4XZQ2#details')

    expect(api.userApi.getAuthenticatedUser).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ headers: { 'X-BoxLite-Referral-Code': '7KMNP4XZQ2' } }),
    )
    expect(businessMount).not.toHaveBeenCalled()
    await act(async () => resolve(userResponse))
    await flush()
    expect(businessMount).toHaveBeenCalledTimes(1)
    expect(document.body.textContent).toContain('Business at /dashboard/boxes?template=python#details')
    expect(api.register).not.toHaveBeenCalled()
  })

  it('keeps the referral for the Turnstile submission and clears it after confirmation', async () => {
    api.register.mockResolvedValue(userResponse.data)
    await render('/dashboard?referral-code=7KMNP4XZQ2')
    expect(api.userApi.getAuthenticatedUser).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ headers: { 'X-BoxLite-Referral-Code': '7KMNP4XZQ2' } }),
    )
    expect(businessMount).not.toHaveBeenCalled()
    await click('Complete challenge')
    api.userApi.getAuthenticatedUser.mockResolvedValue(userResponse)
    await click('Create account')

    expect(api.register).toHaveBeenCalledExactlyOnceWith('token-1', '7KMNP4XZQ2')
    expect(api.userApi.getAuthenticatedUser.mock.calls[1][0]).not.toHaveProperty('headers')
    expect(businessMount).toHaveBeenCalledTimes(1)
    expect(document.body.textContent).not.toContain('referral-code')
  })

  it('retries a temporary Commerce error with the same referral', async () => {
    config.turnstileEnabled = false
    api.userApi.getAuthenticatedUser
      .mockRejectedValueOnce(new RegistrationError('Retry the lookup', 'referral_unavailable'))
      .mockResolvedValueOnce(userResponse)
    await render('/dashboard?referral-code=7KMNP4XZQ2')
    expect(document.querySelector('[role="alert"]')?.textContent).toBe('Retry the lookup')
    expect(businessMount).not.toHaveBeenCalled()
    await click('Try again')
    expect(api.userApi.getAuthenticatedUser.mock.calls.map(([options]) => options.headers)).toEqual([
      { 'X-BoxLite-Referral-Code': '7KMNP4XZQ2' },
      { 'X-BoxLite-Referral-Code': '7KMNP4XZQ2' },
    ])
    expect(businessMount).toHaveBeenCalledTimes(1)
  })

  it.each(['bad-code', '7KMNP4XZQ2'])(
    'waits for an explicit decision when a referral is rejected (%s)',
    async (code) => {
      config.turnstileEnabled = false
      api.userApi.getAuthenticatedUser.mockImplementation(({ headers }) =>
        headers
          ? Promise.reject(new RegistrationError('Code not found', 'invalid_referral_code'))
          : Promise.resolve(userResponse),
      )
      await render(`/dashboard?referral-code=${code}`)

      expect(api.userApi.getAuthenticatedUser).toHaveBeenCalledTimes(code === 'bad-code' ? 0 : 1)
      expect(businessMount).not.toHaveBeenCalled()
      expect(document.body.textContent).toContain('Referral link is invalid')
      await click('Continue without referral')
      expect(businessMount).toHaveBeenCalledTimes(1)
      expect(document.body.textContent).not.toContain('referral-code')
    },
  )

  it('loads Turnstile after a consent-only submission and submits the challenge token', async () => {
    const fetchConfig = vi
      .fn()
      .mockResolvedValueOnce({ legal })
      .mockResolvedValue({ legal, ...widgetConfig })
    api.register.mockRejectedValueOnce(new RegistrationError('Complete verification', 'turnstile_token_required'))
    await render(fetchConfig)
    await act(async () => consentCheckbox().click())
    await click('Continue')
    await flush()
    expect(widgetMount).toHaveBeenCalledTimes(1)
    expect(button('Continue').disabled).toBe(true)
    await click('Complete challenge')
    expect(consentCheckbox().getAttribute('aria-checked')).toBe('false')
    await act(async () => consentCheckbox().click())
    api.userApi.getAuthenticatedUser.mockResolvedValue(userResponse)
    await click('Continue')
    expect(api.register).toHaveBeenLastCalledWith('token-1', undefined, {
      accepted: true,
      tosVersion: legal.tosVersion,
      privacyVersion: legal.privacyVersion,
    })
    expect(businessMount).toHaveBeenCalledTimes(1)
  })

  it('admits an existing account without a second config request when both checks are off', async () => {
    const fetchConfig = vi.fn().mockRejectedValue(new Error('Config unavailable'))
    api.userApi.getAuthenticatedUser.mockResolvedValue(userResponse)
    await render(fetchConfig)
    expect(fetchConfig).not.toHaveBeenCalled()
    expect(businessMount).toHaveBeenCalledTimes(1)
  })

  it('offers retry when the required config refresh stalls for ten seconds', async () => {
    vi.useFakeTimers()
    client.setQueryData(queryKeys.config.all, widgetConfig)
    const fetchConfig = vi
      .fn()
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockResolvedValue({ legal })
    await render(fetchConfig)
    expect(fetchConfig).toHaveBeenCalledTimes(1)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_001)
    })
    await flush()
    expect(button('Try again').disabled).toBe(false)
    expect(businessMount).not.toHaveBeenCalled()
    await click('Try again')
    await flush()
    expect(consentCheckbox().getAttribute('aria-checked')).toBe('false')
    expect(fetchConfig).toHaveBeenCalledTimes(2)
  })

  it('rechecks registration after removing a malformed referral when legal was enabled meanwhile', async () => {
    const fetchConfig = vi.fn().mockResolvedValue({ legal })
    await render('/dashboard?referral-code=bad-code', fetchConfig)
    expect(api.userApi.getAuthenticatedUser).not.toHaveBeenCalled()
    await click('Continue without referral')
    await flush()
    await flush()
    expect(businessMount).not.toHaveBeenCalled()
    expect(consentCheckbox().getAttribute('aria-checked')).toBe('false')
    expect(api.userApi.getAuthenticatedUser.mock.calls[0][0]).not.toHaveProperty('headers')
  })

  it('refreshes config from a tab that cached neither flag, and sends the accepted versions without a challenge', async () => {
    const fetchConfig = vi.fn().mockResolvedValue({ legal })
    await render(fetchConfig)
    expect(fetchConfig).toHaveBeenCalledTimes(1)
    expect(widgetMount).not.toHaveBeenCalled()
    const checkbox = consentCheckbox()
    expect(checkbox.getAttribute('aria-checked')).toBe('false')
    expect(button('Continue').disabled).toBe(true)
    const label = checkbox.labels?.[0]
    assert.isDefined(label, 'Expected a label associated with the consent checkbox')
    await act(async () => label.click())
    expect(checkbox.getAttribute('aria-checked')).toBe('true')
    expect(checkbox.querySelector('[data-slot="checkbox-indicator"]')).not.toBeNull()
    api.userApi.getAuthenticatedUser.mockResolvedValue(userResponse)
    await click('Continue')
    expect(api.register).toHaveBeenCalledWith(undefined, undefined, {
      accepted: true,
      tosVersion: legal.tosVersion,
      privacyVersion: legal.privacyVersion,
    })
    expect(businessMount).toHaveBeenCalledTimes(1)
  })

  it('takes Cancel to existing logout without submitting', async () => {
    await render(async () => ({ legal }))
    await click('Cancel')
    expect(document.body.textContent).toContain('Sign-out route')
    expect(api.register).not.toHaveBeenCalled()
    expect(businessMount).not.toHaveBeenCalled()
  })

  it('refreshes a Turnstile-only form when registration starts requiring consent', async () => {
    const fetchConfig = vi
      .fn()
      .mockResolvedValueOnce(widgetConfig)
      .mockResolvedValue({ ...widgetConfig, legal })
    api.register.mockRejectedValueOnce(
      new RegistrationError('Accept the terms to continue registration', 'consent_required'),
    )
    await render(fetchConfig)
    expect(document.querySelector('[role="checkbox"]')).toBeNull()
    await click('Complete challenge')
    await click('Create account')
    expect(fetchConfig).toHaveBeenCalledTimes(2)
    expect(document.querySelector('[role="checkbox"]')?.getAttribute('aria-checked')).toBe('false')
    expect(button('Continue').disabled).toBe(true)
  })

  it('refreshes changed terms and requires the user to tick again after a version mismatch', async () => {
    const fetchConfig = vi
      .fn()
      .mockResolvedValueOnce({ legal })
      .mockResolvedValue({
        legal: { ...legal, tosVersion: '2026-12-01', tosUrl: 'https://example.com/updated-terms' },
      })
    api.register.mockRejectedValue(
      new RegistrationError('Review the current terms and try again', 'legal_version_mismatch'),
    )
    await render(fetchConfig)
    await act(async () => consentCheckbox().click())
    await click('Continue')
    expect(fetchConfig).toHaveBeenCalledTimes(2)
    expect(document.querySelector('[role="checkbox"]')?.getAttribute('aria-checked')).toBe('false')
    expect(document.querySelector('a[href="https://example.com/updated-terms"]')).not.toBeNull()
    expect(button('Continue').disabled).toBe(true)
  })
  it('waits for a fresh account check when cached user data is available offline', async () => {
    client.setQueryData(['users', 'registration', 'auth0|user'], userResponse.data)
    onlineManager.setOnline(false)
    api.userApi.getAuthenticatedUser.mockResolvedValue(userResponse)
    await render()
    expect(api.userApi.getAuthenticatedUser).not.toHaveBeenCalled()
    expect(businessMount).not.toHaveBeenCalled()
    expect(document.body.textContent).toContain('Loading')
    expect(document.body.textContent).not.toContain('Account setup')
    await act(async () => onlineManager.setOnline(true))
    await flush()
    expect(businessMount).toHaveBeenCalledTimes(1)
  })

  it.each(['initial', 'confirmation', 'lost-response'])(
    'offers recovery when the %s account check stalls for 10 seconds',
    async (phase) => {
      vi.useFakeTimers()
      api.userApi.getAuthenticatedUser.mockReset().mockImplementation(
        ({ timeout }: { timeout?: number }) =>
          new Promise((_resolve, reject) => {
            if (timeout) setTimeout(() => reject(new Error('Operation timed out')), timeout)
          }),
      )
      if (phase !== 'initial') api.userApi.getAuthenticatedUser.mockRejectedValueOnce(required())
      if (phase === 'lost-response') api.register.mockRejectedValue(new Error('Network Error'))
      else api.register.mockResolvedValue(userResponse.data)
      await render()
      if (phase !== 'initial') {
        await click('Complete challenge')
        await click('Create account')
      }
      await act(async () => {
        await vi.advanceTimersByTimeAsync(9_999)
      })
      expect(document.body.textContent).toContain('Loading')
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1)
      })
      await act(async () => {
        await vi.runOnlyPendingTimersAsync()
      })
      expect(button('Try again').disabled).toBe(false)
      expect(businessMount).not.toHaveBeenCalled()
      expect(api.register).toHaveBeenCalledTimes(phase === 'initial' ? 0 : 1)
      api.userApi.getAuthenticatedUser.mockRejectedValue(required())
      await click('Try again')
      expect(button('Create account').disabled).toBe(true)
    },
  )

  it.each(['reconnect', 'invalidation'])(
    'keeps admitted business mounted during %s and transient failure',
    async (trigger) => {
      api.userApi.getAuthenticatedUser.mockResolvedValueOnce(userResponse)
      await render()
      let fail!: (error: Error) => void
      api.userApi.getAuthenticatedUser.mockImplementation(
        () =>
          new Promise((_resolve, reject) => {
            fail = reject
          }),
      )
      await act(async () => {
        if (trigger === 'reconnect') {
          onlineManager.setOnline(false)
          onlineManager.setOnline(true)
        } else {
          void client.invalidateQueries({ queryKey: ['users', 'registration'] })
        }
      })
      await flush()
      expect(api.userApi.getAuthenticatedUser).toHaveBeenCalledTimes(2)
      expect(businessUnmount).not.toHaveBeenCalled()
      expect(document.body.textContent).toContain('Business at /dashboard/boxes?template=python')
      await act(async () => fail(new Error('Network Error')))
      await flush()
      expect(businessUnmount).not.toHaveBeenCalled()
      expect(businessMount).toHaveBeenCalledTimes(1)
    },
  )

  it('revokes admission when a background account check explicitly requires registration', async () => {
    api.userApi.getAuthenticatedUser.mockResolvedValueOnce(userResponse)
    await render()
    await act(async () => {
      await client.invalidateQueries({ queryKey: ['users', 'registration'] })
    })
    await flush()
    expect(businessUnmount).toHaveBeenCalledTimes(1)
    expect(button('Create account').disabled).toBe(true)
  })

  it('requires fresh admission when the authenticated identity changes, even with cached user data', async () => {
    api.userApi.getAuthenticatedUser.mockResolvedValueOnce(userResponse)
    await render()
    auth.user.profile.sub = 'auth0|other'
    client.setQueryData(['users', 'registration', 'auth0|other'], { id: 'auth0|other', name: 'Other' })
    await render()
    expect(businessUnmount).toHaveBeenCalledTimes(1)
    expect(businessMount).toHaveBeenCalledTimes(1)
    expect(button('Create account').disabled).toBe(true)
  })

  it('revokes admission when a background account check rejects the email', async () => {
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
    api.userApi.getAuthenticatedUser
      .mockResolvedValueOnce(userResponse)
      .mockRejectedValue(new RegistrationEmailError('Email required', 'email_required'))
    await render()
    await act(async () => {
      await client.invalidateQueries({ queryKey: ['users', 'registration'] })
    })
    await flush()
    expect(businessUnmount).toHaveBeenCalledTimes(1)
    expect(document.body.textContent).toContain('Use another account')
    consoleError.mockRestore()
  })

  it('blocks cached user data until the fresh account check succeeds', async () => {
    client.setQueryData(['users', 'registration', 'auth0|user'], userResponse.data)
    let resolve!: (value: typeof userResponse) => void
    api.userApi.getAuthenticatedUser.mockReturnValue(
      new Promise((done) => {
        resolve = done
      }),
    )
    await render()
    expect(businessMount).not.toHaveBeenCalled()
    expect(document.body.textContent).toContain('Loading')
    await act(async () => resolve(userResponse))
    await flush()
    expect(businessMount).toHaveBeenCalledTimes(1)
  })

  it('does not admit a cached user after the server requires registration', async () => {
    client.setQueryData(['users', 'registration', 'auth0|user'], userResponse.data)
    await render()
    expect(api.userApi.getAuthenticatedUser).toHaveBeenCalledTimes(1)
    expect(businessMount).not.toHaveBeenCalled()
    expect(button('Create account').disabled).toBe(true)
  })

  it('blocks business providers until the initial account check completes', async () => {
    let resolve!: (value: typeof userResponse) => void
    api.userApi.getAuthenticatedUser.mockReturnValue(
      new Promise((done) => {
        resolve = done
      }),
    )
    await render()
    expect(document.body.textContent).toContain('Loading')
    expect(businessMount).not.toHaveBeenCalled()
    expect(widgetMount).not.toHaveBeenCalled()
    await act(async () => resolve(userResponse))
    await flush()
    expect(businessMount).toHaveBeenCalledTimes(1)
    expect(widgetMount).not.toHaveBeenCalled()
  })

  it('requires a challenge, submits once, and preserves the target URL after confirmation', async () => {
    let complete!: (value: typeof userResponse.data) => void
    api.register.mockReturnValue(
      new Promise((resolve) => {
        complete = resolve
      }),
    )
    await render()
    expect(businessMount).not.toHaveBeenCalled()
    expect(button('Create account').disabled).toBe(true)
    expect(document.querySelector('a[href="https://boxlite.ai/legal/terms"]')?.textContent).toBe('Terms of Service')
    expect(document.querySelector('a[href="https://boxlite.ai/legal/privacy"]')?.textContent).toBe('Privacy Policy')
    expect(document.querySelector('input[type="checkbox"],[role="checkbox"]')).toBeNull()
    await click('Complete challenge')
    await act(async () => {
      button('Create account').click()
      button('Create account').click()
    })
    expect(api.register).toHaveBeenCalledTimes(1)
    expect(api.register).toHaveBeenCalledWith('token-1', undefined)
    expect(button('Creating account…').disabled).toBe(true)
    api.userApi.getAuthenticatedUser.mockResolvedValue(userResponse)
    await act(async () => complete(userResponse.data))
    await flush()
    expect(api.userApi.getAuthenticatedUser).toHaveBeenCalledTimes(2)
    expect(document.body.textContent).toContain('Business at /dashboard/boxes?template=python')
  })

  it.each([
    { created: true, cached: false },
    { created: false, cached: false },
    { created: true, cached: true },
    { created: false, cached: true },
  ])(
    'recovers a lost registration response with a user check (created=$created, cached=$cached)',
    async ({ created, cached }) => {
      if (cached) client.setQueryData(['users', 'registration', 'auth0|user'], userResponse.data)
      api.register.mockRejectedValue(new Error('Network Error'))
      await render()
      await click('Complete challenge')
      if (created) api.userApi.getAuthenticatedUser.mockResolvedValue(userResponse)
      await click('Create account')
      expect(api.register).toHaveBeenCalledTimes(1)
      expect(api.userApi.getAuthenticatedUser).toHaveBeenCalledTimes(2)
      if (created) expect(businessMount).toHaveBeenCalledTimes(1)
      else {
        expect(document.body.textContent).toContain('Registration could not be confirmed')
        expect(button('Create account').disabled).toBe(true)
        expect(widgetMount).toHaveBeenCalledTimes(2)
        expect(businessMount).not.toHaveBeenCalled()
      }
    },
  )

  it.each(['turnstile_verification_failed', 'turnstile_unavailable', 'registration_rate_limit_unavailable'])(
    'offers a new challenge after %s without entering business',
    async (code) => {
      api.register.mockRejectedValue(new RegistrationError('Try again later', code))
      await render()
      await click('Complete challenge')
      await click('Create account')
      expect(document.body.textContent).toContain('Try again later')
      expect(button('Create account').disabled).toBe(true)
      expect(widgetMount).toHaveBeenCalledTimes(2)
      expect(businessMount).not.toHaveBeenCalled()
    },
  )

  it('allows a failed initial check to be retried without mounting the widget', async () => {
    api.userApi.getAuthenticatedUser.mockRejectedValueOnce(new Error('Unavailable'))
    await render()
    expect(widgetMount).not.toHaveBeenCalled()
    expect(document.body.textContent).toContain('We couldn’t confirm your account')
    await click('Try again')
    expect(widgetMount).toHaveBeenCalledTimes(1)
  })

  it('keeps the existing sign-out recovery for registration email rejections', async () => {
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
    api.register.mockRejectedValue(new RegistrationEmailError('Email required', 'email_required'))
    await render()
    await click('Complete challenge')
    await click('Create account')
    expect(document.body.textContent).toContain('Use another account')
    expect(businessMount).not.toHaveBeenCalled()
    consoleError.mockRestore()
  })

  it('offers sign-out recovery when the initial account check rejects the email', async () => {
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
    api.userApi.getAuthenticatedUser.mockRejectedValue(new RegistrationEmailError('Email required', 'email_required'))
    await render()
    expect(document.body.textContent).toContain('Use another account')
    expect(api.register).not.toHaveBeenCalled()
    expect(widgetMount).not.toHaveBeenCalled()
    expect(businessMount).not.toHaveBeenCalled()
    consoleError.mockRestore()
  })
})
