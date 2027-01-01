import { AppDownload } from '@/lib/apps/download'
/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { buttonVariants } from '@/components/ui/button'
import { ChevronRight } from '@/components/ui/icon'
import { Sheet, SheetContent, SheetHeader, SheetTitle } from '@/components/ui/sheet'
import { Spinner } from '@/components/ui/spinner'
import { useDeleteFile, useUploadFile } from '@/hooks/mutations/useAppMutations'
import { useVolumeListing } from '@/hooks/queries/useAppsQuery'
import { errorBody, errorText } from '@/lib/apps/client'
import { formatBytes, relTime } from '@/lib/apps/format'
import type { AppDetail, AppStorage, VolumeEntry } from '@/lib/apps/types'
import { handleApiError } from '@/lib/error-handling'
import { useRef, useState } from 'react'
import { toast } from 'sonner'
import { useConfirm } from './confirm'
import { EmptyNote } from './spec'
import { ToolButton } from './SubNav'

// The files of one volume in a side panel, read through the environment's Box (the same route
// the App volume-files API exposes). Folders open in place, files download, uploads land
// in the open folder, and a file or folder can be deleted after a confirmation.

const MAX_UPLOAD = 50 * 1024 * 1024

const join = (dir: string, name: string) => `${dir === '/' ? '' : dir}/${name}`

function Breadcrumb({ volume, path, onOpen }: { volume: string; path: string; onOpen: (path: string) => void }) {
  const parts = path.split('/').filter(Boolean)
  return (
    <span className="flex min-w-0 flex-wrap items-center gap-1 font-mono text-body [overflow-wrap:anywhere]">
      <button type="button" className="min-h-6 text-foreground hover:underline" onClick={() => onOpen('/')}>
        {volume}
      </button>
      {parts.map((part, i) => (
        <span key={i} className="flex min-w-0 items-center gap-1">
          <span className="text-border">/</span>
          <button
            type="button"
            className="min-h-6 text-foreground hover:underline"
            onClick={() => onOpen(`/${parts.slice(0, i + 1).join('/')}`)}
          >
            {part}
          </button>
        </span>
      ))}
    </span>
  )
}

/** Why the files cannot be listed, in words that say what to do. */
function unavailable(error: unknown): { title: string; detail: string } {
  const code = errorBody(error)?.code
  if (code === 'not_supported_yet')
    return {
      title: 'File browsing needs a newer supervisor in this Box',
      detail:
        'Restart the services (⋮ › Restart services) or deploy again; the Box then fetches the current supervisor.',
    }
  if (code === 'not_found') return { title: 'Nothing to browse yet', detail: errorText(error) }
  return { title: 'The files could not be read', detail: errorText(error) }
}

export function VolumeFilesSheet({
  app,
  volume,
  onClose,
}: {
  app: AppDetail
  volume: AppStorage
  onClose: () => void
}) {
  const [path, setPath] = useState('/')
  const listing = useVolumeListing(app.id, volume.name, path)
  const { isLoading, refetch, isFetching } = listing
  // The volume's own root is missing until something is written to it: that is an empty volume.
  const emptyRoot =
    path === '/' && errorBody(listing.error)?.code === 'not_found' && /does not exist/.test(errorText(listing.error))
  const error = emptyRoot ? null : listing.error
  const data = emptyRoot ? { volume: volume.name, path: '/', type: 'dir' as const, entries: [] } : listing.data
  const upload = useUploadFile()
  const [confirm, confirmElement] = useConfirm()
  const input = useRef<HTMLInputElement>(null)

  const send = async (file: File) => {
    if (file.size > MAX_UPLOAD) return toast.error(`${file.name} is ${formatBytes(file.size)}; the limit is 50 MB`)
    const target = join(path, file.name)
    const exists = data?.entries.some((e) => e.name === file.name)
    if (exists) {
      const ok = await confirm({
        title: `Replace ${file.name}?`,
        body: (
          <>
            {volume.name}:{target} already exists. The app sees the new file at once.
          </>
        ),
        confirmLabel: 'Replace',
        danger: true,
      })
      if (!ok) return
    }
    try {
      const out = await upload.mutateAsync({
        appId: app.id,
        volume: volume.name,
        path: target,
        file,
        overwrite: !!exists,
      })
      toast.success(`Uploaded ${file.name}`, { description: `${volume.name}:${out.path} · ${formatBytes(out.bytes)}` })
    } catch (err) {
      handleApiError(err, `Could not upload ${file.name}`)
    }
  }

  const remove = useDeleteFile()
  const del = async (entry: VolumeEntry) => {
    const folder = entry.type === 'dir'
    const target = join(path, entry.name)
    const ok = await confirm({
      title: `Delete ${entry.name}${folder ? ' and everything in it' : ''}?`,
      body: (
        <>
          {volume.name}:{target} is removed from the volume and the app can no longer read it. This cannot be undone.
        </>
      ),
      confirmLabel: 'Delete',
      danger: true,
    })
    if (!ok) return
    try {
      await remove.mutateAsync({ appId: app.id, volume: volume.name, path: target, folder })
      toast.success(`Deleted ${entry.name}`, { description: `${volume.name}:${target}` })
    } catch (err) {
      handleApiError(err, `Could not delete ${entry.name}`)
    }
  }
  const fileUrl = (entry: VolumeEntry) =>
    `/apps/${encodeURIComponent(app.id)}/volumes/${encodeURIComponent(volume.name)}/files?env=${encodeURIComponent(app.environment)}&path=${encodeURIComponent(join(path, entry.name))}`

  const entries = data
    ? [...data.entries].sort((a, b) =>
        (a.type === 'dir') === (b.type === 'dir') ? a.name.localeCompare(b.name) : a.type === 'dir' ? -1 : 1,
      )
    : []
  return (
    <Sheet open onOpenChange={(open) => !open && onClose()}>
      <SheetContent
        className="w-full max-w-[600px] overflow-y-auto font-sans"
        data-testid={`volume-files-${volume.name}`}
      >
        <SheetHeader className="gap-1 pr-7 [overflow-wrap:anywhere]">
          <SheetTitle className="font-display text-section font-semibold">{volume.name}</SheetTitle>
          <span className="text-body text-muted-foreground">
            {[volume.sizeBytes !== null ? formatBytes(volume.sizeBytes) : null, `mounted at ${volume.mountPath}`]
              .filter(Boolean)
              .join(' · ')}
          </span>
        </SheetHeader>
        <div className="mt-2 flex flex-wrap items-center gap-3">
          <Breadcrumb volume={volume.name} path={path} onOpen={setPath} />
          <span className="ml-auto flex gap-1">
            <ToolButton onClick={() => refetch()} loading={isFetching && !isLoading}>
              Refresh
            </ToolButton>
            <ToolButton
              requiresWrite
              primary
              loading={upload.isPending}
              disabled={!!error}
              onClick={() => input.current?.click()}
            >
              Upload file
            </ToolButton>
            <input
              ref={input}
              type="file"
              className="hidden"
              aria-label={`Upload a file to ${volume.name}`}
              onChange={(e) => {
                const file = e.target.files?.[0]
                e.target.value = ''
                if (file) void send(file)
              }}
            />
          </span>
        </div>
        {path !== '/' && (
          <button
            type="button"
            aria-label="Parent folder"
            onClick={() => setPath(path.split('/').slice(0, -1).join('/') || '/')}
            className="flex min-h-11 w-full items-center border-b px-2 text-body hover:bg-accent focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
          >
            ../
          </button>
        )}
        {error ? (
          <EmptyNote title={unavailable(error).title}>{unavailable(error).detail}</EmptyNote>
        ) : isLoading || !data ? (
          <div className="flex items-center gap-2 py-6 text-body text-muted-foreground">
            <Spinner className="size-4" /> Reading {volume.name} (a sleeping app wakes first)…
          </div>
        ) : entries.length === 0 ? (
          <EmptyNote title={path === '/' ? 'This volume is empty' : 'This folder is empty'}>
            Files the app writes under {join(volume.mountPath, path.slice(1)).replace(/\/$/, '')} show up here.
          </EmptyNote>
        ) : (
          <div>
            {entries.map((entry) => {
              const folder = entry.type === 'dir'
              return (
                <div
                  key={entry.name}
                  className="flex min-h-11 flex-wrap items-center gap-2 border-b border-border/60 py-1.5 text-body max-sm:[&>button]:min-h-10"
                >
                  {folder ? (
                    <button
                      type="button"
                      aria-label={`Open ${entry.name}`}
                      onClick={() => setPath(join(path, entry.name))}
                      className="flex min-h-9 min-w-0 flex-1 items-center justify-between gap-1 px-2 text-left hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring [overflow-wrap:anywhere]"
                    >
                      {entry.name}/
                      <ChevronRight className="size-3.5 shrink-0 text-muted-foreground" />
                    </button>
                  ) : (
                    <>
                      <span className="min-w-0 grow basis-24 px-2 [overflow-wrap:anywhere]">
                        <span>{entry.name}</span>
                        <span className="block text-meta text-muted-foreground" title={entry.modified_at}>
                          {formatBytes(entry.size)} · {relTime(entry.modified_at)}
                        </span>
                      </span>
                      <AppDownload
                        path={fileUrl(entry)}
                        filename={entry.name}
                        aria-label={`Download ${entry.name}`}
                        className={buttonVariants({ variant: 'outline', size: 'sm', className: 'ml-auto' })}
                      >
                        Download
                      </AppDownload>
                    </>
                  )}
                  <ToolButton
                    requiresWrite
                    danger
                    label={`Delete ${entry.name}`}
                    loading={remove.isPending && remove.variables?.path === join(path, entry.name)}
                    onClick={() => void del(entry)}
                  >
                    Delete
                  </ToolButton>
                </div>
              )
            })}
          </div>
        )}
        {confirmElement}
      </SheetContent>
    </Sheet>
  )
}
