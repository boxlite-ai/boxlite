// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useState } from 'react'
import { generatePath } from 'react-router-dom'
import { agentSetup, type DeviceCode, type ModelChoice } from '@/api/agent-setup'
import { useApi } from '@/hooks/useApi'
import { RoutePath } from '@/enums/RoutePath'
import { Button } from '@/components/ui/button'

export function AgentSetup({
  org,
  box,
  agent,
  field,
  signingIn,
}: {
  org: string
  box: string
  agent: 'codex' | 'opencode'
  field: string
  signingIn: (active: boolean) => void
}) {
  const api = useApi()
  const [models, setModels] = useState<ModelChoice[]>([])
  const [model, select] = useState('')
  const [code, showCode] = useState<DeviceCode>()
  const [status, report] = useState('')
  const [loading, setLoading] = useState(false)
  const [login, setLogin] = useState(false)
  const [attempt, refresh] = useState(0)
  const [method, connected] = useState('')
  function restart(signIn: boolean) {
    select('')
    setModels([])
    setLogin(signIn)
    refresh((n) => n + 1)
  }

  useEffect(() => {
    const controller = new AbortController()
    const { signal } = controller
    showCode(undefined)
    report('')
    setLoading(true)
    signingIn(login)
    connected('')
    void agentSetup(api, org, box, agent, signal, login ? showCode : undefined, connected)
      .then((choices) => {
        if (signal.aborted) return
        if (login) {
          setLogin(false)
          return
        }
        setModels(choices)
        if (!choices.length) report('No models found. Use the agent default or check your credentials.')
      })
      .catch(() => {
        if (!signal.aborted)
          report(
            login ? 'Sign-in ended. Try again or use Terminal.' : 'Models unavailable. You can use the agent default.',
          )
      })
      .finally(() => {
        if (!signal.aborted) setLoading(false)
      })
    return () => {
      controller.abort()
      signingIn(false)
    }
  }, [api, org, box, agent, attempt, login, signingIn])

  const efforts = models.find((m) => m.id === model)?.efforts ?? []
  const groups = new Map<string, ModelChoice[]>()
  for (const m of models) {
    const provider = m.id.slice(0, m.id.indexOf('/'))
    const choices = groups.get(provider) ?? []
    choices.push(m)
    groups.set(provider, choices)
  }
  const option = (choice: ModelChoice) => (
    <option key={choice.id} value={choice.id}>
      {choice.name}
    </option>
  )
  return (
    <>
      <label>
        Model
        <select name="model" className={field} value={model} onChange={(e) => select(e.target.value)}>
          <option value="">Agent default</option>
          {agent === 'codex'
            ? models.map(option)
            : Array.from(groups, ([name, choices]) => (
                <optgroup label={name} key={name}>
                  {choices.map(option)}
                </optgroup>
              ))}
        </select>
      </label>
      {!!efforts.length && (
        <label>
          Reasoning effort
          <select key={model} name="reasoning" className={field}>
            <option value="">Model default</option>
            {efforts.map((e) => (
              <option key={e}>{e}</option>
            ))}
          </select>
        </label>
      )}
      <div className="grid gap-2 text-meta">
        <p role="status">{loading ? (login ? 'Waiting for ChatGPT authorization…' : 'Loading models…') : status}</p>
        {login && code && loading && (
          <div className="grid gap-2 rounded-control border p-3">
            <p>Enter this code on the OpenAI page.</p>
            <strong className="select-all font-mono text-lg">{code.userCode}</strong>
            <a className="underline" href={code.verificationUrl} target="_blank" rel="noreferrer">
              Open ChatGPT ↗
            </a>
          </div>
        )}
        {method ? (
          <p>Configured with {method}</p>
        ) : agent === 'codex' ? (
          <p>Sign in only on a trusted Box. Others with write access may see the code or use this login.</p>
        ) : (
          <p>
            To connect a provider, run <code>opencode auth login</code> in Terminal, then refresh models.
          </p>
        )}
        <div className="flex flex-wrap items-center gap-2">
          {agent === 'codex' && !method && (
            <Button type="button" size="sm" variant="outline" onClick={() => restart(!login)}>
              {login ? (loading ? 'Cancel sign-in' : 'Back to models') : 'Sign in with ChatGPT'}
            </Button>
          )}
          {!login && (
            <Button type="button" size="sm" variant="quiet" disabled={loading} onClick={() => restart(false)}>
              Refresh models
            </Button>
          )}
          <a
            className="underline"
            href={generatePath(RoutePath.BOX_TERMINAL, { boxId: encodeURIComponent(box) })}
            target="_blank"
            rel="noreferrer"
          >
            Open terminal ↗
          </a>
        </div>
        <details>
          <summary className="cursor-pointer">Use an API key</summary>
          Configure your provider in Terminal to read a Box environment variable, or choose a provider secret when
          creating a new Box.
          <a
            className="block underline"
            target="_blank"
            rel="noreferrer"
            href={
              agent === 'codex'
                ? 'https://developers.openai.com/codex/config-advanced/'
                : 'https://opencode.ai/docs/providers/'
            }
          >
            Provider setup guide ↗
          </a>
        </details>
      </div>
    </>
  )
}
