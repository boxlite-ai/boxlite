/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useState, type FormEvent } from 'react'
import { BoxliteError } from '@/api/errors'
import type { SecretSpec } from '@/api/secret-types'
import { AsciiButton } from './ascii'
import { bearerHeader, presetSpec, type SecretTemplate } from './secretPresets'
import { SecretIcon, SecretTemplates } from './SecretTemplates'
import { ArrowLeft, Plus } from './ui/icon'
import { Dialog, DialogDescription, DialogTitle } from './ui/dialog'
import { FormDialogBody, FormDialogContent, FormDialogFooter, FormDialogHeader } from './ui/form-dialog'
import { Input } from './ui/input'
import { Textarea } from './ui/textarea'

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
  initialTemplate?: SecretTemplate
  restoreFocus?: () => void
  fromBox?: boolean
  busy: boolean
  error: string
}

export function CreateSecretDialog({ onClose, onCreate, initialTemplate, restoreFocus, fromBox, busy, error }: Props) {
  const [choice, setChoice] = useState(initialTemplate)
  const [search, setSearch] = useState('')
  const [submitted, setSubmitted] = useState(false)
  const preset = choice === 'custom' ? undefined : choice
  const [headerRows, setHeaderRows] = useState([0])
  const addHeader = () => setHeaderRows([...headerRows, Math.max(...headerRows) + 1])
  const [validation, setValidation] = useState('')
  function clearErrors() {
    setValidation('')
    setSubmitted(false)
  }
  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (busy) return
    setSubmitted(true)
    const data = new FormData(event.currentTarget)
    const field = (key: string) => String(data.get(key) ?? '')
    if (preset) {
      const spec = presetSpec(preset, field)
      if (typeof spec === 'string') return setValidation(spec)
      setValidation('')
      void onCreate(spec)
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
      name: field('name'),
      value: field('value'),
      hosts,
      headers: Object.fromEntries(names.map((name, index) => [name, templates[index]])),
      ...(field('placeholder') && { placeholder: field('placeholder') }),
    })
  }
  return (
    <Dialog open onOpenChange={(open) => !open && !busy && onClose()}>
      <FormDialogContent showCloseButton={!busy} className="sm:max-w-[640px]" onCloseAutoFocus={restoreFocus}>
        <FormDialogHeader className="pr-12">
          <DialogTitle className="flex items-center gap-2.5">
            {choice && <SecretIcon template={choice} />}
            {choice ? (preset?.provider ?? 'Custom secret') : 'Create secret'}
          </DialogTitle>
          <DialogDescription>
            {fromBox
              ? 'This secret stays in your organization even if you cancel Box creation.'
              : choice
                ? 'BoxLite replaces existing headers on HTTPS requests to trusted hosts.'
                : 'Choose a provider or set your own hosts and headers.'}
          </DialogDescription>
        </FormDialogHeader>
        <FormDialogBody key={choice ? 'fields' : 'choices'}>
          {!choice ? (
            <div className="grid min-w-0 gap-4">
              <Input
                autoFocus
                type="search"
                aria-label="Search templates"
                placeholder="Search by provider, service or host"
                className="h-10"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
              />
              <SecretTemplates search={search} onSelect={setChoice} />
            </div>
          ) : (
            <form
              id="create-secret"
              className="grid grid-cols-1 gap-5 text-body [&_input]:font-mono"
              onSubmit={submit}
              onChange={clearErrors}
              autoComplete="off"
            >
              {preset?.instructions && (
                <p className="text-body text-muted-foreground" id="secret-instructions">
                  {preset.service && <strong className="text-foreground">{preset.service}. </strong>}
                  {preset.instructions}
                </p>
              )}
              <div className="grid min-w-0 gap-4 sm:grid-cols-2 [&_input]:h-10">
                <div className={preset?.usernameLabel ? 'sm:col-span-full' : undefined}>
                  <label>
                    <span className="form-field-label">Name</span>
                    <Input
                      autoFocus
                      name="name"
                      defaultValue={preset?.name}
                      placeholder="registry-pull"
                      required
                      pattern="[A-Za-z0-9_\-]{1,64}"
                      aria-describedby="secret-name-hint"
                    />
                  </label>
                  <p id="secret-name-hint" className="mt-1.5 text-meta text-muted-foreground">
                    Use 1–64 characters (A–Z, a–z, 0–9, - or _).
                  </p>
                </div>
                {preset?.usernameLabel && (
                  <label>
                    <span className="form-field-label">{preset.usernameLabel}</span>
                    <Input name="username" type="password" autoComplete="new-password" required />
                  </label>
                )}
                <div>
                  <label>
                    <span className="form-field-label">Secret value</span>
                    <Input
                      type="password"
                      name="value"
                      autoComplete="new-password"
                      required
                      aria-describedby={preset?.instructions ? 'secret-instructions' : undefined}
                    />
                  </label>
                  <div className="mt-1.5 flex flex-wrap justify-between gap-2 text-meta text-muted-foreground">
                    Hidden after saving.
                    {preset && (
                      <a href={preset.url} target="_blank" rel="noreferrer" className="resource-guide-link min-h-6">
                        {preset.instructions
                          ? 'Setup guide'
                          : preset.provider === 'GitHub'
                            ? 'Get token'
                            : 'Get API key'}{' '}
                        ↗
                      </a>
                    )}
                  </div>
                </div>
              </div>
              {preset ? (
                <dl className="grid grid-cols-1 gap-3 rounded-control border bg-muted/40 p-4 text-meta sm:grid-cols-[auto_1fr] sm:gap-x-6">
                  <dt className="self-center text-muted-foreground">
                    {preset.hostSuffix === undefined ? (
                      'Allowed host'
                    ) : (
                      <label htmlFor="secret-host">Allowed host</label>
                    )}
                  </dt>
                  <dd className="min-w-0 font-mono [overflow-wrap:anywhere]">
                    {preset.hostSuffix === undefined ? (
                      preset.host
                    ) : (
                      <Input
                        name="host"
                        id="secret-host"
                        placeholder={preset.host}
                        required
                        autoCapitalize="none"
                        spellCheck={false}
                      />
                    )}
                  </dd>
                  <dt className="text-muted-foreground">Request header</dt>
                  <dd className="font-mono [overflow-wrap:anywhere]">
                    {preset.header}: {preset.template}
                  </dd>
                </dl>
              ) : (
                <div className="grid min-w-0 grid-cols-1 gap-4 border-t pt-5">
                  <label>
                    <span className="form-field-label">Hosts (one per line)</span>
                    <Textarea name="hosts" className="font-mono" placeholder="api.example.com" required />
                  </label>
                  <fieldset className="grid min-w-0 gap-3 rounded-control border bg-muted/30 p-4">
                    <legend className="px-1 font-semibold">Request headers</legend>
                    {headerRows.map((row) => (
                      <div key={row} className="flex flex-wrap items-end gap-3">
                        <label className="min-w-32 flex-1">
                          <span className="form-field-label">Header name</span>
                          <Input name="header" defaultValue={row === 0 ? bearerHeader.header : ''} required />
                        </label>
                        <label className="min-w-36 flex-1">
                          <span className="form-field-label">Template</span>
                          <Input name="template" defaultValue={row === 0 ? bearerHeader.template : ''} required />
                        </label>
                        {headerRows.length > 1 && (
                          <AsciiButton
                            onClick={() => {
                              clearErrors()
                              setHeaderRows(headerRows.filter((id) => id !== row))
                            }}
                          >
                            Remove
                          </AsciiButton>
                        )}
                      </div>
                    ))}
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <p className="text-meta text-muted-foreground">
                        Use <code className="text-foreground">{'{value}'}</code> once per template.
                      </p>
                      <AsciiButton size="sm" onClick={addHeader}>
                        <Plus aria-hidden className="size-3.5" /> Add header
                      </AsciiButton>
                    </div>
                  </fieldset>
                  <label>
                    <span className="form-field-label">Guest placeholder (optional)</span>
                    <Input name="placeholder" placeholder="Generated from the name" />
                  </label>
                </div>
              )}
            </form>
          )}
        </FormDialogBody>
        {(validation || (submitted && error)) && (
          <p role="alert" className="shrink-0 px-6 pb-3 text-body text-destructive-foreground">
            {validation || error}
          </p>
        )}
        <FormDialogFooter className="flex-wrap gap-2 max-sm:px-3">
          {choice && (
            <AsciiButton
              variant="quiet"
              className="mr-auto px-2"
              disabled={busy}
              onClick={() => {
                setChoice(undefined)
                clearErrors()
                setHeaderRows([0])
                setSearch('')
              }}
            >
              <ArrowLeft aria-hidden className="size-4 max-sm:hidden" /> Back
            </AsciiButton>
          )}
          <AsciiButton disabled={busy} onClick={onClose} className="max-sm:px-2">
            Cancel
          </AsciiButton>
          {choice && (
            <AsciiButton type="submit" form="create-secret" variant="primary" disabled={busy} className="max-sm:px-2">
              Create secret
            </AsciiButton>
          )}
        </FormDialogFooter>
      </FormDialogContent>
    </Dialog>
  )
}
