/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ResourceIdentity, ResourceLoadingState, StatusIndicator } from '@/components/ResourceLayout'
import { useMemo, useState } from 'react'
import { MoreHorizontal, UserRound, Users } from '@/components/ui/icon'
import {
  ColumnDef,
  flexRender,
  getCoreRowModel,
  getPaginationRowModel,
  getSortedRowModel,
  SortingState,
  useReactTable,
} from '@tanstack/react-table'
import { OrganizationInvitation, OrganizationUser } from '@boxlite-ai/api-client'
import { Pagination } from '@/components/Pagination'
import { Button } from '@/components/ui/button'
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu'
import { TableHeader, TableRow, TableHead, TableBody, TableCell, Table } from '@/components/ui/table'
import { RemoveOrganizationMemberDialog } from '@/components/OrganizationMembers/RemoveOrganizationMemberDialog'
import { CancelOrganizationInvitationDialog } from '@/components/OrganizationMembers/CancelOrganizationInvitationDialog'
import { capitalize, cn } from '@/lib/utils'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { TableEmptyState } from '../TableEmptyState'

interface DataTableProps {
  data: OrganizationUser[]
  invitations: OrganizationInvitation[]
  loadingData: boolean
  onRemoveMember: (userId: string) => Promise<boolean>
  loadingMemberAction: Record<string, boolean>
  ownerMode: boolean
  onCancelInvitation: (invitationId: string) => Promise<boolean>
  onResendInvitation: (invitation: OrganizationInvitation) => Promise<boolean>
  loadingInvitationAction: Record<string, boolean>
}

type MemberRow = (OrganizationUser & { kind: 'member' }) | (OrganizationInvitation & { kind: 'invitation' })

function MemberIdentity({ email }: { email: string }) {
  return (
    <ResourceIdentity icon={<UserRound />}>
      <span className="font-mono text-body font-semibold [overflow-wrap:anywhere]">{email}</span>
    </ResourceIdentity>
  )
}

function compactCell(column: string, row: MemberRow) {
  if (column === 'email') return 'max-md:min-w-0 max-md:self-center'
  if (column === 'actions') return 'max-md:col-start-2 max-md:row-start-1'
  if (row.kind === 'member' && (column === 'invitedBy' || column === 'expiresAt')) return 'max-md:sr-only'
  return 'max-md:col-span-full max-md:grid max-md:grid-cols-[4rem_minmax(0,1fr)] max-md:gap-2'
}

/** Combines members and pending invitations while preserving permission-gated role and invitation actions. */
export function OrganizationMemberTable({
  data,
  invitations,
  loadingData,
  onRemoveMember,
  loadingMemberAction,
  ownerMode,
  onCancelInvitation,
  onResendInvitation,
  loadingInvitationAction,
}: DataTableProps) {
  const [sorting, setSorting] = useState<SortingState>([])
  const [action, setAction] = useState<MemberRow | null>(null)
  const rows = useMemo<MemberRow[]>(
    () => [
      ...data.map((member) => ({ ...member, kind: 'member' as const })),
      ...(ownerMode ? invitations.map((invitation) => ({ ...invitation, kind: 'invitation' as const })) : []),
    ],
    [data, invitations, ownerMode],
  )

  const isLoading = (row: MemberRow) =>
    row.kind === 'member' ? loadingMemberAction[row.userId] : loadingInvitationAction[row.id]

  const columns = getColumns({
    onAction: setAction,
    onResendInvitation,
    isLoading,
    ownerMode,
  })

  const table = useReactTable({
    data: rows,
    columns,
    getRowId: (row) => (row.kind === 'member' ? `member:${row.userId}` : `invitation:${row.id}`),
    getCoreRowModel: getCoreRowModel(),
    getPaginationRowModel: getPaginationRowModel(),
    onSortingChange: setSorting,
    getSortedRowModel: getSortedRowModel(),
    state: {
      sorting,
    },
    initialState: {
      pagination: {
        pageSize: DEFAULT_PAGE_SIZE,
      },
    },
  })

  const pageRows = table.getRowModel().rows
  const handleConfirmAction = async () => {
    if (!action) return false
    const success = await (action.kind === 'member' ? onRemoveMember(action.userId) : onCancelInvitation(action.id))
    if (success) setAction(null)
    return success
  }

  return (
    <>
      <div>
        <div className="max-md:overflow-hidden max-md:rounded-surface max-md:border max-md:border-border">
          <Table
            aria-label="Members and invitations"
            className={
              ownerMode
                ? 'resource-table w-full table-fixed md:min-w-[640px] md:[&_td:last-child]:px-2'
                : 'resource-table w-full table-fixed md:min-w-[400px]'
            }
          >
            <colgroup className="max-md:hidden">
              <col className={ownerMode ? 'w-[31%]' : 'w-[60%]'} />
              <col className={ownerMode ? 'w-[13%]' : 'w-[20%]'} />
              <col className={ownerMode ? 'w-[11%]' : 'w-[20%]'} />
              {ownerMode && (
                <>
                  <col className="w-[19%]" />
                  <col className="w-[19%]" />
                  <col className="w-[7%]" />
                </>
              )}
            </colgroup>
            <TableHeader className={loadingData || pageRows.length === 0 ? 'hidden' : 'max-md:sr-only'}>
              {table.getHeaderGroups().map((headerGroup) => (
                <TableRow key={headerGroup.id}>
                  {headerGroup.headers.map((header) => {
                    return (
                      <TableHead key={header.id}>
                        {header.isPlaceholder ? null : flexRender(header.column.columnDef.header, header.getContext())}
                      </TableHead>
                    )
                  })}
                </TableRow>
              ))}
            </TableHeader>
            <TableBody className="max-md:block">
              {loadingData ? (
                <TableRow>
                  <TableCell colSpan={columns.length}>
                    <ResourceLoadingState title="Loading members…" />
                  </TableCell>
                </TableRow>
              ) : pageRows.length ? (
                pageRows.map((row) => (
                  <TableRow
                    key={row.id}
                    data-state={row.getIsSelected() && 'selected'}
                    className={cn(
                      'max-md:grid max-md:!h-auto max-md:grid-cols-[minmax(0,1fr)_auto] max-md:gap-x-2 max-md:gap-y-1.5 max-md:px-4 max-md:py-3 max-md:[&_td]:p-0',
                      isLoading(row.original) && 'opacity-50 pointer-events-none',
                    )}
                  >
                    {row.getVisibleCells().map((cell) => {
                      const { id, columnDef } = cell.column
                      return (
                        <TableCell key={cell.id} className={compactCell(id, row.original)}>
                          {id !== 'email' && typeof columnDef.header === 'string' && (
                            <span aria-hidden="true" className="text-meta text-muted-foreground md:hidden">
                              {columnDef.header}
                            </span>
                          )}
                          {flexRender(columnDef.cell, cell.getContext())}
                        </TableCell>
                      )
                    })}
                  </TableRow>
                ))
              ) : (
                <TableEmptyState
                  colSpan={columns.length}
                  message="No members or invitations found."
                  icon={<Users className="size-6" />}
                  description="Organization members and pending invitations appear here."
                />
              )}
            </TableBody>
          </Table>
        </div>
        <Pagination table={table} entityName="Members" />
      </div>

      {action?.kind === 'member' && (
        <RemoveOrganizationMemberDialog
          email={action.email}
          open
          onOpenChange={(open) => {
            if (!open) setAction(null)
          }}
          onRemoveMember={handleConfirmAction}
          loading={isLoading(action)}
        />
      )}
      {action?.kind === 'invitation' && (
        <CancelOrganizationInvitationDialog
          email={action.email}
          open
          onOpenChange={(open) => {
            if (!open) setAction(null)
          }}
          onCancelInvitation={handleConfirmAction}
          expired={new Date(action.expiresAt) < new Date()}
          loading={isLoading(action)}
        />
      )}
    </>
  )
}

const getColumns = ({
  onAction,
  onResendInvitation,
  isLoading,
  ownerMode,
}: {
  onAction: (row: MemberRow) => void
  onResendInvitation: (invitation: OrganizationInvitation) => Promise<boolean>
  isLoading: (row: MemberRow) => boolean
  ownerMode: boolean
}): ColumnDef<MemberRow>[] => {
  const columns: ColumnDef<MemberRow>[] = [
    {
      accessorKey: 'email',
      header: 'Email',
      cell: ({ row }) => <MemberIdentity email={row.original.email} />,
    },
    {
      id: 'status',
      header: 'Status',
      accessorFn: (row) =>
        row.kind === 'member' ? 'Member' : new Date(row.expiresAt) < new Date() ? 'Expired' : 'Invited',
      cell: ({ getValue }) => <StatusIndicator label={getValue<string>()} color="hsl(var(--muted-foreground))" />,
    },
    {
      accessorKey: 'role',
      header: 'Role',
      cell: ({ row }) => <span className="text-meta text-muted-foreground">{capitalize(row.original.role)}</span>,
    },
  ]

  if (ownerMode) {
    columns.push(
      {
        id: 'invitedBy',
        header: 'Invited by',
        cell: ({ row }) => (
          <span
            className="block text-meta text-muted-foreground [overflow-wrap:anywhere]"
            title={row.original.kind === 'invitation' ? row.original.invitedBy : undefined}
          >
            {row.original.kind === 'invitation' ? row.original.invitedBy : '—'}
          </span>
        ),
      },
      {
        id: 'expiresAt',
        header: 'Expires',
        cell: ({ row }) => {
          const expires = row.original.kind === 'invitation' ? new Date(row.original.expiresAt).toLocaleString() : '—'
          return (
            <span className="block font-mono text-meta text-muted-foreground [overflow-wrap:anywhere]" title={expires}>
              {expires}
            </span>
          )
        },
      },
    )
    columns.push({
      id: 'actions',
      cell: ({ row }) => {
        const item = row.original
        // The API refuses to remove a user from their own personal organization.
        if (item.kind === 'member' && item.isDefaultForUser) {
          return null
        }
        const expired = item.kind === 'invitation' && new Date(item.expiresAt) < new Date()

        return (
          <div className="text-right">
            <DropdownMenu>
              <DropdownMenuTrigger asChild disabled={isLoading(item)}>
                <Button variant="quiet" size="icon-sm" className="max-md:size-11">
                  <span className="sr-only">Open menu for {item.email}</span>
                  <MoreHorizontal className="h-4 w-4" />
                </Button>
              </DropdownMenuTrigger>

              <DropdownMenuContent align="end">
                {item.kind === 'invitation' && expired && (
                  <DropdownMenuItem
                    className="cursor-pointer"
                    disabled={isLoading(item)}
                    onClick={() => onResendInvitation(item)}
                  >
                    Resend
                  </DropdownMenuItem>
                )}
                <DropdownMenuItem
                  disabled={isLoading(item)}
                  className="cursor-pointer text-red-600 dark:text-red-400"
                  onClick={() => onAction(item)}
                >
                  {item.kind === 'member' || expired ? 'Remove' : 'Cancel'}
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
        )
      },
    })
  }

  return columns
}
