import { AgentEmptyState } from '../AgentEmptyState'
import { AppDownload } from '@/lib/apps/download'
/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Sheet, SheetContent, SheetHeader, SheetTitle } from '@/components/ui/sheet'
import { Spinner } from '@/components/ui/spinner'
import { useAppSql, useDatabaseActivity, useRestoreDatabase } from '@/hooks/mutations/useAppMutations'
import { useAppDatabase, useTableRows } from '@/hooks/queries/useAppsQuery'
import { formatBytes, relTime, STATUS } from '@/lib/apps/format'
import type { AppDatabaseDetail, AppDetail, AppTable, QueryResult } from '@/lib/apps/types'
import { errorBody, errorText, useAppsScope } from '@/lib/apps/client'
import {
  isDdlKind,
  isWriteKind,
  lineAndColumn,
  loadHistory,
  nextMigrationFile,
  saveHistory,
  statementKinds,
} from '@/lib/apps/sql'
import { handleApiError } from '@/lib/error-handling'
import { cn } from '@/lib/utils'
import { useEffect, useRef, useState } from 'react'
import { toast } from 'sonner'
import { useConfirm } from '../confirm'
import { useAppAction } from '../useAppAction'
import {
  CopyIconButton,
  copyWithNotice,
  downloadCsv,
  EmptyNote,
  GridHeader,
  GridRow,
  HoverActions,
  SearchField,
  StatusBadge,
} from '../spec'
import { FilterChip, Screen, ToolButton, Workbench } from '../SubNav'

// The environment's Postgres, read through the control plane:
// its tables, a SQL console (read-only unless a write is confirmed; schema
// changes on main go through migrations), migration history from
// boxlite_migrations, backups (named restore points) and the connection the app
// is given. The password is never shown: the app receives it as DATABASE_URL.

type Section = 'tables' | 'sql' | 'migrations' | 'backups' | 'connection'
const SECTION_IDS: Section[] = ['tables', 'sql', 'migrations', 'backups', 'connection']

const asText = (rows: QueryResult['rows']) => rows.map((row) => row.map((cell) => (cell === null ? '' : String(cell))))

/** A download streamed by the control plane (whole table as CSV, or the database as a SQL dump). */
const exportUrl = (app: AppDetail, query: Record<string, string>) =>
  `/apps/${encodeURIComponent(app.id)}/envs/${encodeURIComponent(app.environment)}/db/export?${new URLSearchParams(query)}`

/** An anchor that looks like a ToolButton, for downloads the browser saves itself. */
const DOWNLOAD_LINK =
  'inline-flex h-[28px] items-center border border-border px-[10px] font-sans text-meta text-muted-foreground transition-colors hover:border-brand hover:text-foreground'

const looksJson = (text: string) => /^[[{]/.test(text) && /[\]}]$/.test(text)

/** NULL is shown as such; JSON is collapsed to one line and opens in full on click. */
function Cell({ value }: { value: QueryResult['rows'][number][number] }) {
  const [open, setOpen] = useState(false)
  if (value === null) return <span className="italic text-muted-foreground/60">NULL</span>
  const text = String(value)
  if (typeof value === 'string' && looksJson(text) && text.length > 40) {
    return open ? (
      <button type="button" onClick={() => setOpen(false)} className="text-left">
        <pre className="max-w-[480px] whitespace-pre-wrap break-words text-meta text-foreground">
          {(() => {
            try {
              return JSON.stringify(JSON.parse(text), null, 2)
            } catch {
              return text
            }
          })()}
        </pre>
      </button>
    ) : (
      <button
        type="button"
        onClick={() => setOpen(true)}
        className="max-w-[320px] truncate text-left text-brand"
        title="Show JSON"
      >
        {text}
      </button>
    )
  }
  return <>{text}</>
}

function NoDatabase() {
  return (
    <Screen title="Database">
      <AgentEmptyState
        title="No database yet"
        description="Keep information your app can use again later."
        prompt="Let my app save information so I can view, update, and delete it later."
      />
    </Screen>
  )
}

function Connection({ app, db }: { app: AppDetail; db: AppDatabaseDetail }) {
  const connection = `postgresql://${db.user}@${db.host}/${db.name}?sslmode=require`
  const statusColor = db.status === 'ready' ? STATUS.running : STATUS.idle
  const usedBy = app.database?.injectedInto.length ? app.database.injectedInto.join(', ') : 'no service yet'
  const facts = [
    db.sizeBytes != null ? formatBytes(db.sizeBytes) : null,
    db.tables ? `${db.tables.length} table${db.tables.length === 1 ? '' : 's'}` : null,
    db.backups?.[0] ? `last backup ${relTime(db.backups[0].ts)}` : null,
  ].filter(Boolean)
  return (
    <Screen title="Connection">
      {/* One panel, headed like Volumes: what the database is, how the app reaches it, the rest behind Details. */}
      <section className="border border-border bg-card font-sans">
        <div className="flex flex-wrap items-center gap-x-4 gap-y-2 border-b border-border px-[22px] py-4">
          <h3 className="text-em font-semibold text-foreground">{db.engine}</h3>
          <StatusBadge label={db.status === 'ready' ? 'Ready' : 'Unknown'} color={statusColor} />
          {facts.length > 0 && <span className="text-meta text-muted-foreground">{facts.join(' · ')}</span>}
          <span className="ml-auto flex gap-[6px]">
            <AppDownload
              path={exportUrl(app, { format: 'sql' })}
              title="Schema and data of every table, as SQL"
              className={DOWNLOAD_LINK}
            >
              Download dump
            </AppDownload>
          </span>
        </div>

        <div className="flex flex-col gap-5 px-[22px] py-[18px]">
          <div className="flex flex-col gap-1">
            <Label>Connection string</Label>
            {/* The real string is copied; the page shows its shape only (the password never leaves BoxLite). */}
            <span className="flex items-center gap-2">
              <code className="min-w-0 truncate text-body text-foreground">postgresql://•••••••••••••••• </code>
              <CopyIconButton text={connection} title="Copy connection string" />
            </span>
          </div>
          <div className="grid gap-x-10 gap-y-5 md:grid-cols-2">
            <div className="flex flex-col gap-1">
              <Label>The app gets it as</Label>
              <span className="text-body text-foreground">
                {app.database?.injectedAs ?? 'DATABASE_URL'} <span className="text-muted-foreground">in {usedBy}</span>
              </span>
            </div>
            <div className="flex flex-col gap-1">
              <Label>Password</Label>
              <span className="text-body text-foreground">
                Never shown <span className="text-muted-foreground">· it stays inside BoxLite</span>
              </span>
            </div>
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-3 border-t border-border px-[22px] py-3 text-meta text-muted-foreground">
          <span>
            To work on it from a laptop, your agent connects through BoxLite; no password is written anywhere.
          </span>
          <span className="ml-auto">
            <ToolButton
              onClick={() => void copyWithNotice(localDevPrompt(app), 'Instructions copied. Paste them to your agent.')}
            >
              Copy instructions for your agent
            </ToolButton>
          </span>
        </div>
      </section>
    </Screen>
  )
}

function Label({ children }: { children: string }) {
  return (
    <span className="text-label uppercase tracking-[1.5px] text-muted-foreground">
      <span className="text-brand">▸</span> {children}
    </span>
  )
}

/** For the agent, not the page: how to work against this database from the user's laptop. */
function localDevPrompt(app: AppDetail): string {
  const target = `--app ${app.name} --env ${app.environment}`
  return [
    `From the project directory for ${app.name}:`,
    `- \`boxlite app dev ${target}\` runs the services locally with DATABASE_URL pointing at a local proxy.`,
    `- \`boxlite app psql --proxy ${target}\` gives psql or an ORM a read-only local port. Add --write for write access.`,
    `- \`boxlite app psql ${target} --query "select 1"\` runs a test query.`,
  ].join('\n')
}

function Tables({ app, db, onQuery }: { app: AppDetail; db: AppDatabaseDetail; onQuery: (query: string) => void }) {
  const GRID = 'grid-cols-[minmax(0,1fr)_110px_280px_100px] gap-x-6'
  const [browsing, setBrowsing] = useState<AppTable | null>(null)
  const tables = db.tables ?? []
  return (
    <Screen title="Tables" wide={tables.length > 0}>
      {db.tables === null ? (
        <EmptyNote title="Tables could not be read">{db.errors?.join(' · ')}</EmptyNote>
      ) : tables.length === 0 ? (
        <AgentEmptyState
          title="No tables yet"
          description="Choose what information your app should keep."
          prompt="Let my app save information so I can view, update, and delete it later."
        />
      ) : (
        <>
          <GridHeader
            grid={GRID}
            columns={[
              'Table',
              <span key="rows" className="block text-right">
                Rows
              </span>,
              'Schema',
              '',
            ]}
          />
          {tables.map((table) => (
            <GridRow key={`${table.schema}.${table.name}`} grid={GRID} onClick={() => setBrowsing(table)}>
              <span className="truncate text-foreground">{table.name}</span>
              <span className="text-right tabular-nums text-foreground">
                {table.rows === null ? '—' : table.rows.toLocaleString('en-US')}
              </span>
              <span className="truncate whitespace-nowrap text-muted-foreground">
                {table.schema}
                {table.name === 'boxlite_migrations' && <span className="ml-2">· managed by BoxLite</span>}
              </span>
              <HoverActions>
                <ToolButton onClick={() => setBrowsing(table)}>Browse</ToolButton>
              </HoverActions>
            </GridRow>
          ))}
        </>
      )}
      {browsing && <TableSheet app={app} table={browsing} onQuery={onQuery} onClose={() => setBrowsing(null)} />}
    </Screen>
  )
}

const SNIPPETS: { label: string; sql: string }[] = [
  {
    label: 'Table sizes',
    sql: "select relname, n_live_tup from pg_stat_user_tables where schemaname = 'public' order by n_live_tup desc",
  },
  { label: 'Migrations', sql: 'select file, deployment, applied_at from boxlite_migrations order by file' },
  {
    label: 'Columns',
    sql: "select table_name, column_name, data_type from information_schema.columns where table_schema = 'public' order by table_name, ordinal_position",
  },
]

type SqlDraft = { query: string; runOnOpen: boolean }

function Sql({
  app,
  db,
  draft,
  onEdit,
}: {
  app: AppDetail
  db: AppDatabaseDetail
  draft: SqlDraft
  onEdit: (next: SqlDraft) => void
}) {
  const activity = useDatabaseActivity(app.id, 'sql')
  const sql = useAppSql()
  const { canWrite } = useAppsScope()
  const [confirm, confirmElement] = useConfirm()
  const { query } = draft
  const setQuery = (text: string) => onEdit({ query: text, runOnOpen: false })
  const [history, setHistory] = useState<string[]>(() => loadHistory(app.id, app.environment))
  const [failure, setFailure] = useState<{ query: string; message: string } | null>(null)
  const error = failure?.query === query ? failure.message : null
  const ref = useRef<HTMLTextAreaElement>(null)
  const kinds = statementKinds(query)
  const writes = kinds.filter(isWriteKind)
  const ddl = kinds.filter(isDdlKind)
  const isWrite = writes.length > 0
  const lines = Math.max(query.split('\n').length, 6)
  const migration = nextMigrationFile((db.migrations ?? []).map((m) => m.file))

  const remember = (q: string) => {
    const next = [q, ...history.filter((h) => h !== q)].slice(0, 10)
    setHistory(next)
    saveHistory(app.id, app.environment, next)
  }

  const execute = async (opts: { explain?: boolean; write?: boolean }) => {
    if (activity.inFlight()) return
    setFailure(null)
    try {
      await sql.mutateAsync({ appId: app.id, query, ...opts })
      if (!opts.explain) remember(query)
    } catch (err) {
      const position = Number(errorBody(err)?.position)
      const where = Number.isInteger(position) && position > 0 ? lineAndColumn(query, position) : null
      setFailure({ query, message: `${errorText(err)}${where ? ` (line ${where.line}, column ${where.column})` : ''}` })
    }
  }

  const run = async () => {
    if (activity.inFlight() || !query.trim() || (isWrite && !canWrite)) return
    if (draft.runOnOpen) setQuery(query)
    // The control plane refuses schema changes on main; say so, with the migration to write, before sending.
    if (ddl.length > 0 && app.environment === 'main') {
      setFailure({
        query,
        message: `${ddl.join(', ')} changes the schema, which main only takes through a migration. Ask your agent to add it as migrations/${migration} and deploy, or try it on another environment first.`,
      })
      return
    }
    if (isWrite) {
      const named = [...new Set(writes)].join(', ')
      const ok = await confirm({
        title: `Run ${named} on ${app.environment}?`,
        body: (
          <>
            {kinds.length > 1 ? `${kinds.length} statements run in one transaction and commit together. ` : ''}
            This changes {app.environment}&apos;s data and commits. Take a backup first (Backups) if you may want it
            undone.
          </>
        ),
        confirmLabel: `Run ${named}`,
        danger: true,
      })
      if (!ok) return
    }
    await execute({ write: isWrite })
  }

  useEffect(() => {
    ref.current?.focus()
  }, [])

  useEffect(() => {
    // Wait for the prior request. Editing the draft cancels the table handoff.
    if (draft.runOnOpen && !activity.pending) void run()
  })

  const data = sql.data
  // A local validation failure can leave the previous result in the mutation.
  const ran = sql.variables?.query
  return (
    <Screen
      title="SQL console"
      actions={
        <>
          <ToolButton
            title="Show the plan without running the query"
            disabled={activity.pending || !query.trim()}
            onClick={() => void execute({ explain: true })}
          >
            Explain
          </ToolButton>
          <ToolButton
            primary={!isWrite}
            danger={isWrite}
            requiresWrite={isWrite}
            onClick={() => void run()}
            disabled={activity.pending || !query.trim()}
            title="⌘⏎"
          >
            {activity.pending ? 'Running…' : isWrite ? `Run ${writes[0]} ⌘⏎` : 'Run query ⌘⏎'}
          </ToolButton>
        </>
      }
    >
      <div className="flex flex-wrap items-center gap-1 pb-3">
        <span className="mr-2 text-label uppercase tracking-[1px] text-muted-foreground">Snippets</span>
        {SNIPPETS.map((snippet) => (
          <FilterChip key={snippet.label} selected={query === snippet.sql} onClick={() => setQuery(snippet.sql)}>
            {snippet.label}
          </FilterChip>
        ))}
        {history.length > 0 && (
          <>
            <span className="ml-4 mr-2 text-label uppercase tracking-[1px] text-muted-foreground">Recent</span>
            {history.map((q, i) => (
              <FilterChip key={i} onClick={() => setQuery(q)} title={q}>
                {q.length > 28 ? `${q.slice(0, 28)}…` : q}
              </FilterChip>
            ))}
          </>
        )}
      </div>

      <div className="grid grid-cols-[44px_minmax(0,1fr)] border border-border bg-background">
        <div className="select-none border-r border-border/60 py-3 text-right text-meta leading-[20px] text-muted-foreground/60">
          {Array.from({ length: lines }).map((_, i) => (
            <div key={i} className="pr-2">
              {i + 1}
            </div>
          ))}
        </div>
        <textarea
          aria-label="SQL query"
          wrap="off"
          ref={ref}
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
              e.preventDefault()
              void run()
            }
          }}
          spellCheck={false}
          rows={lines}
          className="resize-none bg-transparent px-3 py-3 font-mono text-body leading-[20px] text-foreground outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
        />
      </div>

      <div className="flex min-h-10 flex-wrap items-center gap-x-3 gap-y-1 py-2 text-meta text-muted-foreground">
        <span className="text-meta uppercase tracking-[2px] text-foreground">
          <span className="text-brand">▸</span> Results
        </span>
        {error ? (
          <span className="text-destructive">Failed</span>
        ) : data ? (
          <>
            {ran && ran !== query && (
              <span className="max-w-[360px] truncate text-warning" title={ran}>
                of an earlier query: {ran.replace(/\s+/g, ' ')}
              </span>
            )}
            {data.columns.length === 0 ? (
              <span className="text-foreground" data-testid="sql-affected">
                {data.row_count ?? 0} {data.row_count === 1 ? 'row' : 'rows'} affected · committed
              </span>
            ) : (
              <>
                <span className="text-foreground">
                  {data.rows.length} rows{data.truncated ? ' (first 1000)' : ''}
                </span>
                <span>· {data.columns.length} columns</span>
              </>
            )}
            {data.elapsed_ms !== undefined && <span>· {data.elapsed_ms} ms</span>}
            <span className="ml-auto flex items-center gap-2">
              <ToolButton onClick={() => downloadCsv(`${app.name}-query.csv`, data.columns, asText(data.rows))}>
                Export CSV
              </ToolButton>
              <CopyIconButton text={JSON.stringify(data.rows)} title="Copy as JSON" />
            </span>
          </>
        ) : (
          <span>{activity.pending ? 'Running…' : 'Read-only unless you run a write. Run a query to see results.'}</span>
        )}
      </div>
      {error && (
        <p
          className="whitespace-pre-wrap border border-destructive/40 bg-destructive/[0.04] px-3 py-2 text-body text-destructive-foreground [overflow-wrap:anywhere]"
          data-testid="sql-error"
        >
          {error}
        </p>
      )}
      {data && !error && data.columns.length > 0 && (
        <div className={cn('overflow-x-auto transition-opacity', ran && ran !== query && 'opacity-50')}>
          <table className="w-full text-left">
            <thead>
              <tr className="border-b border-border text-meta text-muted-foreground">
                <th className="w-[44px] px-3 py-2 font-normal">#</th>
                {data.columns.map((column, i) => (
                  <th key={`${column}-${i}`} className="px-3 py-2 font-normal">
                    {column}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {data.rows.map((row, i) => (
                <tr key={i} className="border-b border-border/60 hover:bg-card/50">
                  <td className="px-3 py-[6px] text-muted-foreground/60">{i + 1}</td>
                  {row.map((cell, j) => (
                    <td
                      key={j}
                      className={cn(
                        'whitespace-pre px-3 py-[6px] text-foreground',
                        typeof cell === 'number' && 'tabular-nums',
                      )}
                    >
                      <Cell value={cell} />
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {confirmElement}
    </Screen>
  )
}

function Migrations({ db, onOpenDeployment }: { db: AppDatabaseDetail; onOpenDeployment: (n: number) => void }) {
  const GRID = 'grid-cols-[minmax(0,1fr)_110px_120px_120px] gap-x-3'
  const migrations = db.migrations ?? []
  return (
    <Screen title="Migrations" wide={migrations.length > 0}>
      {db.migrations === null ? (
        <EmptyNote title="Migrations could not be read">{db.errors?.join(' · ')}</EmptyNote>
      ) : migrations.length === 0 ? (
        <EmptyNote title="No migrations applied">
          Each file under migrations/ runs once, in file order, on the next deploy. Applied files never change.
        </EmptyNote>
      ) : (
        <>
          <GridHeader grid={GRID} columns={['File', 'Deployment', 'Applied', 'Status']} />
          {migrations.map((migration) => (
            <GridRow key={migration.file} grid={GRID}>
              <span className="truncate text-foreground">{migration.file}</span>
              <span className="text-muted-foreground">
                {migration.deployment != null ? (
                  <button
                    type="button"
                    className="underline-offset-2 hover:text-foreground hover:underline"
                    onClick={() => migration.deployment != null && onOpenDeployment(migration.deployment)}
                  >
                    #{migration.deployment}
                  </button>
                ) : (
                  '—'
                )}
              </span>
              <span className="text-muted-foreground">
                {migration.applied_at ? relTime(migration.applied_at) : '—'}
              </span>
              <StatusBadge
                label={
                  migration.status === 'applied' ? 'Applied' : migration.status === 'pending' ? 'Pending' : 'Changed'
                }
                color={
                  migration.status === 'applied'
                    ? STATUS.running
                    : migration.status === 'pending'
                      ? STATUS.idle
                      : STATUS.error
                }
                caps
                className="justify-self-end"
              />
            </GridRow>
          ))}
        </>
      )}
    </Screen>
  )
}

function Backups({ app, db, refresh }: { app: AppDetail; db: AppDatabaseDetail; refresh: () => void }) {
  const activity = useDatabaseActivity(app.id, 'restore')
  const GRID = 'grid-cols-[minmax(0,1fr)_minmax(0,1fr)_120px_220px] gap-x-3'
  const { run, pending } = useAppAction(app.id)
  const restoreDb = useRestoreDatabase()
  const [confirm, confirmElement] = useConfirm()
  const [restoring, setRestoring] = useState<string | null>(null)
  const backups = db.backups ?? []
  const windowHours = db.restoreWindowHours ?? 6
  // Restoring rewinds the database through its history, which only reaches this far back.
  const restorable = (ts: string) => Date.now() - Date.parse(ts) < windowHours * 3_600_000
  const restore = async (id: string, at: string) => {
    if (activity.inFlight()) return
    const when = new Date(at).toLocaleString('en-US')
    const ok = await confirm({
      title: `Restore ${app.environment}'s database to ${when}?`,
      body: (
        <>
          Every row written in {app.environment} since then is replaced by the state at that time. Code, files and other
          environments are not touched. The current state is kept aside first, so this can be undone.
        </>
      ),
      confirmLabel: 'Restore',
      danger: true,
      typeToConfirm: app.environment,
    })
    if (!ok || activity.inFlight()) return
    if (!restorable(at)) {
      toast.error('The backup is outside the restore window.')
      refresh()
      return
    }
    setRestoring(id)
    try {
      const out = await restoreDb.mutateAsync({ appId: app.id, snapshot: id })
      toast.success(`${app.environment} restored to ${when}`, {
        description: `The previous state is kept as ${out.preserved_as}`,
      })
    } catch (error) {
      handleApiError(error, 'Restore failed')
    } finally {
      setRestoring(null)
    }
  }
  return (
    <Screen
      title="Backups"
      actions={
        <ToolButton
          requiresWrite
          loading={pending.includes('createBackup')}
          onClick={() => void run({ type: 'createBackup' }, `Backed up ${app.environment}'s database`)}
        >
          Back up now
        </ToolButton>
      }
      wide={backups.length > 0}
    >
      <p className="pb-3 text-meta text-muted-foreground" data-testid="restore-window">
        A backup names a point in the database&apos;s history; restoring rewinds {app.environment}&apos;s database to
        it. The database keeps {windowHours} hours of history, so a backup can be restored for {windowHours} hours after
        it was taken. Deployments that run migrations also mark the point before them, for rolling a deployment back
        with its data (Deployments); those marks are not listed here.
      </p>
      {db.backups === null ? (
        <EmptyNote title="Backups could not be read">{db.errors?.join(' · ')}</EmptyNote>
      ) : backups.length === 0 ? (
        <EmptyNote title="No backups yet">Take one now; it takes a moment.</EmptyNote>
      ) : (
        <>
          <GridHeader grid={GRID} columns={['Taken', 'Note', 'By', '']} />
          {backups.map((backup) => (
            <GridRow key={backup.id} grid={GRID}>
              <span className="text-foreground" title={backup.ts}>
                {new Date(backup.ts).toLocaleString('en-US')}
              </span>
              <span className="truncate text-muted-foreground">{backup.message ?? '—'}</span>
              <span className="text-muted-foreground">{backup.by}</span>
              <HoverActions className={restoring === backup.id ? 'opacity-100' : undefined}>
                {restorable(backup.ts) ? (
                  <ToolButton
                    requiresWrite
                    disabled={activity.pending}
                    loading={restoring === backup.id}
                    onClick={() => void restore(backup.id, backup.ts)}
                  >
                    Restore to {app.environment}
                  </ToolButton>
                ) : (
                  <span
                    className="text-meta text-muted-foreground"
                    title={`Older than the database's ${windowHours}-hour history`}
                  >
                    outside the {windowHours} h window
                  </span>
                )}
              </HoverActions>
            </GridRow>
          ))}
        </>
      )}
      {confirmElement}
    </Screen>
  )
}

/** Rows of one table in a side panel, so browsing does not lose the list. Paging and search run in the database. */
function TableSheet({
  app,
  table,
  onQuery,
  onClose,
}: {
  app: AppDetail
  table: AppTable
  onQuery: (query: string) => void
  onClose: () => void
}) {
  const PAGE = 20
  const [page, setPage] = useState(0)
  const [filter, setFilter] = useState('')
  const [needle, setNeedle] = useState('')
  // Typing filters after a short pause, server-side, across the whole table.
  useEffect(() => {
    const id = window.setTimeout(() => {
      setNeedle(filter.trim())
      setPage(0)
    }, 250)
    return () => window.clearTimeout(id)
  }, [filter])
  const { data, isFetching, error } = useTableRows(app.id, table.name, needle, PAGE, page * PAGE)
  const ident = `"${table.name.replace(/"/g, '""')}"`
  const currentFilter = filter.trim()
  const where = currentFilter ? ` where ${ident}::text ilike '%${currentFilter.replace(/'/g, "''")}%'` : ''
  const total = data?.total ?? 0
  const from = total === 0 ? 0 : page * PAGE + 1
  const to = Math.min(total, (page + 1) * PAGE)
  return (
    <Sheet open onOpenChange={(open) => !open && onClose()}>
      <SheetContent className="w-full max-w-[760px] overflow-y-auto font-sans">
        <SheetHeader>
          <SheetTitle className="pr-7 font-display text-section font-semibold [overflow-wrap:anywhere]">
            {table.schema}.{table.name}
          </SheetTitle>
        </SheetHeader>
        <div className="mt-2 flex flex-wrap items-center gap-2 text-body text-muted-foreground">
          <SearchField value={filter} onChange={setFilter} placeholder={`Search ${table.name}…`} />
          <span className="ml-auto flex flex-wrap gap-1">
            <ToolButton
              onClick={() => {
                onClose()
                onQuery(`select *\nfrom ${table.schema}.${ident}${where}\nlimit 100;`)
              }}
            >
              Query in SQL console
            </ToolButton>
            <AppDownload
              path={exportUrl(app, { table: table.name, format: 'csv' })}
              title={`Every row of ${table.name}, not only this page`}
              className={DOWNLOAD_LINK}
            >
              Export CSV
            </AppDownload>
          </span>
        </div>
        <div className="flex flex-wrap items-center gap-2 text-meta text-muted-foreground">
          <span>
            {!data
              ? ''
              : total === 0
                ? 'No rows match'
                : `Rows ${from}–${to} of ${total.toLocaleString('en-US')}${needle ? ' matching' : ''} · ${app.environment}`}
          </span>
          <span className="ml-auto flex gap-1">
            <ToolButton disabled={page === 0 || isFetching} onClick={() => setPage((p) => p - 1)}>
              ← Previous
            </ToolButton>
            <ToolButton disabled={to >= total || isFetching} onClick={() => setPage((p) => p + 1)}>
              Next →
            </ToolButton>
          </span>
        </div>
        {error ? (
          <div className="py-6 text-body text-destructive">
            {error instanceof Error ? error.message : String(error)}
          </div>
        ) : !data ? (
          <div className="flex items-center gap-2 py-8 text-body text-muted-foreground">
            <Spinner className="size-4" /> Loading rows…
          </div>
        ) : (
          <div
            tabIndex={0}
            role="region"
            aria-label={`Rows of ${table.schema}.${table.name}`}
            className={cn(
              'overflow-x-auto transition-opacity focus-visible:ring-2 focus-visible:ring-ring',
              isFetching && 'opacity-50',
            )}
          >
            <table className="w-full text-left text-body">
              <thead>
                <tr className="border-b border-border text-meta text-muted-foreground">
                  {data.columns.map((column, i) => (
                    <th key={`${column}-${i}`} className="whitespace-nowrap px-3 py-2 font-normal">
                      <span className="block text-foreground">{column}</span>
                      {data.types?.[i] && (
                        <span className="block text-label text-muted-foreground">{data.types[i]}</span>
                      )}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {data.rows.map((row, i) => (
                  <tr key={i} className="border-b border-border/60 hover:bg-card/50">
                    {row.map((cell, j) => (
                      <td
                        key={j}
                        className={cn(
                          'whitespace-nowrap px-3 py-[7px] text-foreground',
                          typeof cell === 'number' && 'tabular-nums',
                        )}
                      >
                        <Cell value={cell} />
                      </td>
                    ))}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </SheetContent>
    </Sheet>
  )
}

export function DatabaseTab({
  app,
  section,
  onSection,
  onOpenDeployment,
}: {
  app: AppDetail
  section?: string
  onSection: (next: Section) => void
  onOpenDeployment: (n: number) => void
}) {
  const { data: db, isLoading, error, refetch } = useAppDatabase(app.id, !!app.database)
  const current: Section = SECTION_IDS.includes(section as Section) ? (section as Section) : 'tables'
  // A query handed over from another screen (a table's panel) opens in the console.
  const [draft, setDraft] = useState<SqlDraft>({ query: SNIPPETS[0].sql, runOnOpen: false })
  if (!app.database || db?.status === 'none') {
    return (
      <Workbench<Section> items={[]} value="tables" onChange={onSection}>
        <NoDatabase />
      </Workbench>
    )
  }
  if (isLoading || !db) {
    return (
      <Screen title="Database">
        {error ? (
          <EmptyNote title="The database could not be reached">
            {error instanceof Error ? error.message : String(error)}
          </EmptyNote>
        ) : (
          <div className="flex items-center gap-2 py-8 text-body text-muted-foreground">
            <Spinner className="size-4" /> Connecting to the database (a sleeping database takes a few seconds)…
          </div>
        )}
      </Screen>
    )
  }
  return (
    <Workbench<Section>
      items={[
        { id: 'tables', label: 'Tables', count: db.tables?.length },
        { id: 'sql', label: 'SQL console' },
        { id: 'migrations', label: 'Migrations', count: db.migrations?.length },
        { id: 'backups', label: 'Backups', count: db.backups?.length },
        { id: 'connection', label: 'Connection' },
      ]}
      value={current}
      onChange={onSection}
    >
      {current === 'tables' ? (
        <Tables
          app={app}
          db={db}
          onQuery={(query) => {
            setDraft({ query, runOnOpen: true })
            onSection('sql')
          }}
        />
      ) : current === 'sql' ? (
        <Sql app={app} db={db} draft={draft} onEdit={setDraft} />
      ) : current === 'migrations' ? (
        <Migrations db={db} onOpenDeployment={onOpenDeployment} />
      ) : current === 'backups' ? (
        <Backups app={app} db={db} refresh={refetch} />
      ) : (
        <Connection app={app} db={db} />
      )}
    </Workbench>
  )
}
