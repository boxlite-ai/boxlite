import { setRunnerOutbound } from './network-policy'
import { Runner } from '../entities/runner.entity'

describe('outbound policy runner control', () => {
  afterEach(() => jest.restoreAllMocks())

  const runner = { apiUrl: 'http://runner.test/', apiKey: 'test-key', apiVersion: '2' } as Runner

  it('sends an authenticated replacement and waits for acknowledgement', async () => {
    const fetcher = jest.spyOn(global, 'fetch').mockResolvedValue(new Response('{}', { status: 200 }))
    await setRunnerOutbound(runner, 'box/1', { mode: 'enabled', allow_net: [] })
    expect(fetcher).toHaveBeenCalledWith(
      'http://runner.test/v1/boxes/box%2F1/network/outbound',
      expect.objectContaining({
        method: 'PUT',
        headers: { Authorization: 'Bearer test-key', 'Content-Type': 'application/json' },
        body: '{"mode":"enabled","allow_net":[]}',
      }),
    )
  })

  it('keeps ordinary V0 updates free of proxy protocol headers', async () => {
    const fetcher = jest.spyOn(global, 'fetch').mockResolvedValue(new Response('{}', { status: 200 }))
    await setRunnerOutbound({ ...runner, apiVersion: '0' } as Runner, 'box', { mode: 'enabled', allow_net: [] }, 41)
    expect(new Headers(fetcher.mock.calls[0][1]?.headers).has('X-Boxlite-Box-Updated-At-Ms')).toBe(false)
  })

  it('keeps the locked row timestamp on both the update and compensation', async () => {
    const fetcher = jest.spyOn(global, 'fetch').mockResolvedValue(new Response('{}', { status: 200 }))
    await setRunnerOutbound(runner, 'box', { mode: 'disabled', allow_net: [] }, 41)
    await setRunnerOutbound(runner, 'box', { mode: 'enabled', allow_net: [] }, 41)
    expect(fetcher.mock.calls.map(([, init]) => new Headers(init?.headers).get('X-Boxlite-Box-Updated-At-Ms'))).toEqual(
      ['41', '41'],
    )
    await expect(setRunnerOutbound(runner, 'box', { mode: 'enabled', allow_net: [] }, NaN)).rejects.toThrow('timestamp')
    expect(fetcher).toHaveBeenCalledTimes(2)
  })

  it('rejects legacy runners instead of reporting success', async () => {
    jest.spyOn(global, 'fetch').mockResolvedValue(new Response('not found', { status: 404 }))
    await expect(setRunnerOutbound(runner, 'box1', { mode: 'enabled', allow_net: [] })).rejects.toMatchObject({
      response: expect.objectContaining({ code: 'unsupported' }),
    })
  })

  it('falls back to the proxy endpoint', async () => {
    const fetcher = jest.spyOn(global, 'fetch').mockResolvedValue(new Response('{}', { status: 200 }))
    await setRunnerOutbound({ proxyUrl: 'http://proxy.test', apiKey: 'k' } as Runner, 'box1', {
      mode: 'disabled',
      allow_net: [],
    })
    expect(fetcher).toHaveBeenCalledWith('http://proxy.test/v1/boxes/box1/network/outbound', expect.anything())
  })

  it('refuses a runner without a control endpoint', async () => {
    const fetcher = jest.spyOn(global, 'fetch')
    await expect(setRunnerOutbound({} as Runner, 'box1', { mode: 'enabled', allow_net: [] })).rejects.toThrow(
      'no control endpoint',
    )
    expect(fetcher).not.toHaveBeenCalled()
  })

  it('reports an unacknowledged request as retryable', async () => {
    jest.spyOn(global, 'fetch').mockRejectedValue(new Error('timeout'))
    await expect(setRunnerOutbound(runner, 'box1', { mode: 'enabled', allow_net: [] })).rejects.toThrow(
      'not acknowledged',
    )
  })

  it('maps an untyped runner failure to upstream_unavailable', async () => {
    jest.spyOn(global, 'fetch').mockResolvedValue(new Response('bad gateway', { status: 502 }))
    await expect(setRunnerOutbound(runner, 'box1', { mode: 'enabled', allow_net: [] })).rejects.toMatchObject({
      response: { message: 'Runner rejected outbound policy', code: 'upstream_unavailable' },
      status: 502,
    })
  })

  it('preserves a typed runtime refusal', async () => {
    jest.spyOn(global, 'fetch').mockResolvedValue(
      new Response(
        JSON.stringify({
          error: { message: 'box stopped', code: 'invalid_state' },
        }),
        { status: 409 },
      ),
    )
    await expect(setRunnerOutbound(runner, 'box1', { mode: 'enabled', allow_net: [] })).rejects.toMatchObject({
      response: { message: 'box stopped', code: 'invalid_state' },
    })
  })
})
