/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useState, type FormEvent } from 'react'
import type { SecretSpec } from '@/api/secret-types'
import { AsciiButton } from './ascii'
import { Dialog, DialogDescription, DialogTitle } from './ui/dialog'
import { FormDialogBody, FormDialogContent, FormDialogFooter, FormDialogHeader } from './ui/form-dialog'
import { Input } from './ui/input'
import { Textarea } from './ui/textarea'

interface Props {
  onClose: () => void
  onCreate: (spec: SecretSpec) => Promise<void>
  busy: boolean
  error: string
}

export function CreateSecretDialog({ onClose, onCreate, busy, error }: Props) {
  const [headerRows, setHeaderRows] = useState([0])
  const [validation, setValidation] = useState('')
  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (busy) return
    const data = new FormData(event.currentTarget)
    const field = (key: string) => String(data.get(key) ?? '')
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
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <FormDialogContent>
        <FormDialogHeader>
          <DialogTitle>Create secret</DialogTitle>
          <DialogDescription>Choose which hosts and request headers can use this credential.</DialogDescription>
        </FormDialogHeader>
        <FormDialogBody>
          <form id="create-secret" className="grid gap-4" onSubmit={submit} autoComplete="off">
            <label>
              Name
              <Input name="name" required pattern="[A-Za-z0-9_\-]{1,64}" aria-describedby="secret-name-hint" />
            </label>
            <small id="secret-name-hint" className="-mt-3 text-muted-foreground">
              Use 1–64 characters (A–Z, a–z, 0–9, - or _).
            </small>
            <label>
              Secret value
              <Input type="password" name="value" autoComplete="new-password" required />
            </label>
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
            {(validation || error) && <p role="alert">{validation || error}</p>}
          </form>
        </FormDialogBody>
        <FormDialogFooter>
          <AsciiButton onClick={onClose}>Cancel</AsciiButton>
          <AsciiButton type="submit" form="create-secret" variant="primary" disabled={busy}>
            Create secret
          </AsciiButton>
        </FormDialogFooter>
      </FormDialogContent>
    </Dialog>
  )
}
