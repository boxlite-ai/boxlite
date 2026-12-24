import {
  CreateApiKeyPermissionsEnum as Permission,
  CreateApiKeyProxyPermissionsEnum as Proxy,
} from '@boxlite-ai/api-client'
import { CREATE_API_KEY_PERMISSIONS_GROUPS } from '@/constants/CreateApiKeyPermissionsGroups'
import { ResourcePermission } from './resource-permissions'

/** Labels describe enforced operations, rather than assuming write implies read or delete. */
export const API_KEY_PERMISSION_LABELS: Record<string, string> = {
  'write:boxes': 'Operate boxes',
  'delete:boxes': 'Delete boxes',
  'read:apps': 'View Apps',
  'write:apps': 'Manage Apps',
  'delete:apps': 'Delete Apps',
  'read:volumes': 'View volumes',
  'write:volumes': 'Manage volumes',
  'delete:volumes': 'Delete volumes',
  'read:images': 'View image catalog',
  'write:images': 'Manage image aliases',
  'delete:images': 'Delete images',
  'read:registries': 'View registries',
  'write:registries': 'Manage registry credentials',
  'delete:registries': 'Delete registry credentials',
  'read:secrets': 'View secret metadata',
  'write:secrets': 'Create and delete secrets',
  'read:members': 'View members',
  'write:members': 'Manage members and invitations',
  'write:webhooks': 'Manage webhooks',
  'write:templates': 'Manage legacy templates',
  'delete:templates': 'Delete legacy templates',
  'read:audit_logs': 'View audit logs',
  'read:proxies': 'View outbound proxies',
  'write:proxies': 'Create and update outbound proxies',
  'delete:proxies': 'Delete outbound proxies',
}
export const API_KEY_PERMISSION_HELP: Record<string, string> = {
  'write:boxes': 'Operate boxes across this organization, including terminal access.',
  'delete:boxes': 'Allows deleting boxes in this organization.',
  'read:apps': 'View Apps and their environments across this organization.',
  'write:apps': 'Create and deploy Apps, and manage their environments across this organization.',
  'delete:apps': 'Allows deleting Apps in this organization.',
  'write:images': 'Includes creating and deleting image aliases.',
  'write:members': 'Includes member and invitation management, and API key revocation.',
  'write:webhooks':
    'Manage the callback URL, send tests, view its signing secret, and receive organization-wide Box and Volume events even without the corresponding read permissions.',
}
export const SUPPORTED_API_KEY_PERMISSIONS: ResourcePermission[] = [
  ...Object.values(Permission),
  ...Object.values(Proxy),
].filter((permission) => permission !== Permission.UNKNOWN_DEFAULT_OPEN_API)
export const STANDARD_API_KEY_PERMISSIONS = Object.values(Permission).filter(
  (permission) => permission !== Permission.WRITE_WEBHOOKS && permission !== Permission.UNKNOWN_DEFAULT_OPEN_API,
)

const primaryGroupNames = ['Boxes', 'Apps', 'Volumes', 'Images', 'Registries', 'Members', 'Secrets']
const permissionGroups = [
  ...primaryGroupNames.map((name) => CREATE_API_KEY_PERMISSIONS_GROUPS.find((group) => group.name === name)!),
  ...CREATE_API_KEY_PERMISSIONS_GROUPS.filter((group) => !primaryGroupNames.includes(group.name)),
]
const groupedPermissions = new Set(permissionGroups.flatMap((group) => group.permissions))

export const API_KEY_PERMISSION_GROUPS = [
  ...permissionGroups,
  {
    name: 'Other permissions',
    permissions: SUPPORTED_API_KEY_PERMISSIONS.filter((permission) => !groupedPermissions.has(permission)),
  },
]
export const IMPLICIT_BOX_READ = 'Reading boxes is included and cannot be disabled here.'

export function apiKeyPermissionSummary(permissions: readonly string[]): string {
  const unique = [...new Set(permissions)]
  if (!unique.length) return 'No permissions selected'
  if (unique.length === 1)
    return unique[0] === 'write:boxes' ? 'Box operations' : (API_KEY_PERMISSION_LABELS[unique[0]] ?? unique[0])
  const groups = API_KEY_PERMISSION_GROUPS.filter((group) => group.permissions.some((p) => unique.includes(p)))
  const known = new Set<string>(API_KEY_PERMISSION_GROUPS.flatMap((group) => group.permissions))
  if (groups.length === 1 && unique.every((p) => known.has(p)))
    return `${groups[0].name} · ${unique.length} permissions`
  return `${unique.length} permissions`
}

export function apiKeyExpirationLabel(expiresAt?: string | Date | null): string {
  if (!expiresAt) return 'No expiration'
  const date = new Date(expiresAt)
  if (!Number.isFinite(date.getTime())) return 'Unknown expiration'
  if (date.getTime() <= Date.now()) return 'Expired'
  const days = Math.ceil((date.getTime() - Date.now()) / 86400000)
  return `In ${days} day${days === 1 ? '' : 's'}`
}
export function apiKeyExpirationDate(expiresAt?: string | Date | null): string {
  return expiresAt
    ? new Date(expiresAt).toLocaleString('en-US', { dateStyle: 'medium', timeStyle: 'long' })
    : 'No expiration'
}

/** Presets are exact capability bundles, never a partial intersection with available scopes. */
export const API_KEY_ACCESS_PRESETS: {
  id: string
  label: string
  description: string
  permissions: ResourcePermission[]
}[] = [
  {
    id: 'operate',
    label: 'Operate boxes',
    description: 'Create, start and stop boxes, and use the terminal. Box deletion is not included.',
    permissions: [Permission.WRITE_BOXES],
  },
  {
    id: 'lifecycle',
    label: 'Manage box lifecycle',
    description: 'Create, operate and delete boxes. Useful for automation that cleans up its resources.',
    permissions: [Permission.WRITE_BOXES, Permission.DELETE_BOXES],
  },
  {
    id: 'volumes',
    label: 'Use boxes with volumes',
    description: 'Create and operate boxes with managed volumes. Box and volume deletion are not included.',
    permissions: [Permission.WRITE_BOXES, Permission.READ_VOLUMES, Permission.WRITE_VOLUMES],
  },
]
