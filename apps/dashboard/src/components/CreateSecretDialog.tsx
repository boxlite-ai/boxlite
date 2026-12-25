/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useState, type FormEvent } from 'react'
import { BoxliteError } from '@/api/errors'
import type { SecretSpec } from '@/api/secret-types'
import { AsciiButton } from './ascii'
import { Dialog, DialogDescription, DialogTitle } from './ui/dialog'
import { FormDialogBody, FormDialogContent, FormDialogFooter, FormDialogHeader } from './ui/form-dialog'
import { Input } from './ui/input'
import { Textarea } from './ui/textarea'

const presets = [
  ['OpenAI', 'api.openai.com', 'https://platform.openai.com/api-keys'],
  ['Anthropic', 'api.anthropic.com', 'https://platform.claude.com/settings/keys', 'x-api-key'],
  ['Gemini', 'generativelanguage.googleapis.com', 'https://aistudio.google.com/apikey', 'x-goog-api-key'],
  ['DeepSeek', 'api.deepseek.com', 'https://platform.deepseek.com/api_keys'],
  ['OpenRouter', 'openrouter.ai', 'https://openrouter.ai/settings/keys'],
  ['GitHub', 'api.github.com', 'https://github.com/settings/tokens'],
].map(([provider, host, url, header]) => ({
  provider,
  name: provider.toLowerCase(),
  host,
  url,
  header: header || 'Authorization',
  template: header ? '{value}' : 'Bearer {value}',
}))

export function creationError(error: unknown) {
  const messages: Record<number, string> = {
    400: 'Check the secret fields, allowed hosts and header templates.',
    403: 'You do not have permission to perform this action.',
    409: 'A secret with this name already exists in this organization.',
    503: 'The secret service is temporarily unavailable.',
  }
  return (
    messages[error instanceof BoxliteError ? (error.statusCode ?? 0) : 0] ?? 'Secret creation could not be confirmed.'
  )
}

interface Props {
  onClose: () => void
  onCreate: (spec: SecretSpec) => Promise<void>
  fromBox?: boolean
  busy: boolean
  error: string
}

export function CreateSecretDialog({ onClose, onCreate, fromBox, busy, error }: Props) {
  const [provider, setProvider] = useState('')
  const [search, setSearch] = useState('')
  const [submitted, setSubmitted] = useState(false)
  const matches = presets.filter((item) => item.name.includes(search.trim().toLowerCase()))
  const preset = presets.find((item) => item.provider === provider)
  const [headerRows, setHeaderRows] = useState([0])
  const [validation, setValidation] = useState('')
  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (busy) return
    setSubmitted(true)
    const data = new FormData(event.currentTarget)
    const field = (key: string) => String(data.get(key) ?? '')
    const credential = { name: field('name'), value: field('value') }
    if (preset) {
      void onCreate({ ...credential, hosts: [preset.host], headers: { [preset.header]: preset.template } })
      return
    }
    const hosts = field('hosts')
      .split(/\r?\n/)
      .map((host) => host.trim())
      .filter(Boolean)
    if (!hosts.length) return setValidation('Enter at least one host.')
    const templates = data.getAll('template').map(String)
    const names = data.getAll('header').map((name) => String(name).trim())
    if (new Set(names.map((name) => name.toLowerCase())).size !== names.length)
      return setValidation('Use a different name for each header.')
    if (templates.some((template) => !/^[^{}]*\{value\}[^{}]*$/.test(template)))
      return setValidation('Each header template needs exactly one {value} and no other braces.')
    setValidation('')
    void onCreate({
      ...credential,
      hosts,
      headers: Object.fromEntries(names.map((name, index) => [name, templates[index]])),
      ...(field('placeholder') && { placeholder: field('placeholder') }),
    })
  }
  return (
    <Dialog open onOpenChange={(open) => !open && !busy && onClose()}>
      <FormDialogContent showCloseButton={!busy}>
        <FormDialogHeader>
          <DialogTitle>{provider || 'Create secret'}</DialogTitle>
          <DialogDescription>
            {fromBox
              ? 'This secret stays in your organization even if you cancel Box creation.'
              : 'Choose a provider or configure a custom host and request headers.'}
          </DialogDescription>
        </FormDialogHeader>
        <FormDialogBody>
          {!provider ? (
            <div className="grid gap-4">
              <Input
                type="search"
                aria-label="Search templates"
                placeholder="Search templates"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
              />
              <div className="grid grid-cols-2 gap-3 sm:grid-cols-3">
                {matches.map((item) => (
                  <AsciiButton
                    key={item.name}
                    className="h-20 flex-col gap-2"
                    onClick={() => setProvider(item.provider)}
                  >
                    <img className="size-6 dark:invert" src={'/providers/' + item.name + '.svg'} alt="" />
                    {item.provider}
                  </AsciiButton>
                ))}
              </div>
              {!matches.length && <p role="status">No matching providers.</p>}
              <AsciiButton onClick={() => setProvider('Custom secret')}>Custom secret</AsciiButton>
            </div>
          ) : (
            <form key={provider} id="create-secret" className="grid gap-4" onSubmit={submit} autoComplete="off">
              {preset && (
                <div className="grid gap-1 break-all border-l-2 border-brand pl-3 text-meta">
                  <strong>
                    Only used for <span>{preset.host}</span>
                  </strong>
                  <a href={preset.url} target="_blank" rel="noreferrer" className="w-fit underline">
                    Get {preset.provider === 'GitHub' ? 'token' : 'API key'} ↗
                  </a>
                  <details>
                    <summary className="cursor-pointer py-1">Advanced settings</summary>
                    <code>
                      {preset.header}: {preset.template}
                    </code>
                  </details>
                </div>
              )}
              <label>
                Name
                <Input
                  name="name"
                  defaultValue={preset?.name}
                  required
                  pattern="[A-Za-z0-9_\-]{1,64}"
                  aria-describedby="secret-name-hint"
                />
              </label>
              <small id="secret-name-hint" className="-mt-3 text-muted-foreground">
                Use 1–64 characters (A–Z, a–z, 0–9, - or _).
              </small>
              <label>
                Secret value
                <Input type="password" name="value" autoComplete="new-password" required />
              </label>
              {!preset && (
                <>
                  <label>
                    Hosts (one per line)
                    <Textarea name="hosts" placeholder="api.example.com" required />
                  </label>
                  <fieldset className="grid gap-2">
                    <legend>Request headers</legend>
                    {headerRows.map((row) => (
                      <div key={row} className="flex flex-wrap items-end gap-2">
                        <label className="min-w-32 flex-1">
                          Header name
                          <Input name="header" placeholder="Authorization" required />
                        </label>
                        <label className="min-w-36 flex-1">
                          Template
                          <Input name="template" placeholder="Bearer {value}" required />
                        </label>
                        {headerRows.length > 1 && (
                          <AsciiButton onClick={() => setHeaderRows(headerRows.filter((id) => id !== row))}>
                            Remove
                          </AsciiButton>
                        )}
                      </div>
                    ))}
                    <AsciiButton
                      className="justify-self-start"
                      onClick={() => setHeaderRows([...headerRows, Math.max(...headerRows) + 1])}
                    >
                      Add header
                    </AsciiButton>
                  </fieldset>
                  <label>
                    Guest placeholder (optional)
                    <Input name="placeholder" />
                  </label>
                </>
              )}
              {(validation || (submitted && error)) && <p role="alert">{validation || error}</p>}
            </form>
          )}
        </FormDialogBody>
        <FormDialogFooter className="flex-wrap gap-2">
          {provider && (
            <AsciiButton
              variant="quiet"
              className="mr-auto"
              disabled={busy}
              onClick={() => {
                setProvider('')
                setValidation('')
                setSubmitted(false)
                setHeaderRows([0])
                setSearch('')
              }}
            >
              Back
            </AsciiButton>
          )}
          <AsciiButton disabled={busy} onClick={onClose}>
            Cancel
          </AsciiButton>
          {provider && (
            <AsciiButton type="submit" form="create-secret" variant="primary" disabled={busy}>
              Create secret
            </AsciiButton>
          )}
        </FormDialogFooter>
      </FormDialogContent>
    </Dialog>
  )
}
