/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { Logger } from '@nestjs/common'
import type { Request, Response } from 'express'
import type { AnalyticsService } from '../analytics/services/analytics.service'
import { delegatedSource } from '../auth/mcp-delegation'
import { VOLUME_STORAGE_BACKENDS } from '../box/dto/create-volume.dto'
import { CustomHeaders } from '../common/constants/header.constants'
import {
  AuthContext,
  AuthContextType,
  isAuthContext,
  isOrganizationAuthContext,
} from '../common/interfaces/auth-context.interface'
import { SystemRole } from '../user/enums/system-role.enum'
import { clientFamily } from './client-family'

// Keys are registered Express route templates. Never construct one from the URL.
const operations = new Map(
  Object.entries({
    'POST /api/v1/boxes': 'box.create',
    'DELETE /api/v1/boxes/:boxId': 'box.delete',
    'POST /api/v1/boxes/:boxId/start': 'box.start',
    'POST /api/v1/boxes/:boxId/stop': 'box.stop',
    'PUT /api/v1/boxes/:boxId/network/inbound': 'network.inbound.update',
    'PUT /api/v1/boxes/:boxId/network/outbound': 'network.outbound.update',
    'POST /api/v1/boxes/:boxId/exec': 'execution.start',
    'POST /api/v1/boxes/:boxId/executions/:execId/signal': 'execution.signal',
    'DELETE /api/v1/boxes/:boxId/executions/:execId': 'execution.kill',
    'PUT /api/v1/boxes/:boxId/files': 'file.upload',
    'GET /api/v1/boxes/:boxId/files': 'file.download',
    'POST /api/v1/boxes/:boxId/ssh': 'ssh.configure',
    'POST /api/v1/boxes/:boxId/ssh/enable': 'ssh.enable',
    'DELETE /api/v1/boxes/:boxId/ssh': 'ssh.disable',
    'POST /api/v1/boxes/:boxId/network/tunnel': 'tunnel.prepare',
    'DELETE /api/v1/boxes/:boxId/network/tunnel': 'tunnel.revoke',
    'POST /api/v1/checkpoints': 'checkpoint.create',
    'DELETE /api/v1/checkpoints/:key': 'checkpoint.delete',
    'POST /api/v1/images/:name/aliases': 'image.alias.create',
    'DELETE /api/v1/images/:name/aliases/:alias': 'image.alias.delete',
    'DELETE /api/v1/images/:name': 'image.delete',
    'POST /api/images/:idOrRef/aliases': 'image.alias.create',
    'DELETE /api/images/:idOrRef/aliases/:alias': 'image.alias.delete',
    'DELETE /api/images/:idOrRef': 'image.delete',
    'POST /api/v1/images/registries': 'registry.create',
    'DELETE /api/v1/images/registries/:id': 'registry.delete',
    'POST /api/images/registries': 'registry.create',
    'PUT /api/images/registries/:id': 'registry.update',
    'DELETE /api/images/registries/:id': 'registry.delete',
    'POST /api/v1/volumes': 'volume.create',
    'DELETE /api/v1/volumes/:volumeId': 'volume.delete',
    'POST /api/volumes': 'volume.create',
    'DELETE /api/volumes/:volumeId': 'volume.delete',
    'POST /api/v1/domains': 'domain.claim',
    'PUT /api/v1/domains/:domain/target': 'domain.bind',
    'DELETE /api/v1/domains/:domain/target': 'domain.unbind',
    'POST /api/organizations/:organizationId/custom-domains': 'custom_domain.create',
    'POST /api/organizations/:organizationId/custom-domains/:id/verify': 'custom_domain.verify',
    'POST /api/organizations/:organizationId/custom-domains/:id/prepare': 'custom_domain.prepare',
    'POST /api/organizations/:organizationId/custom-domains/:id/advance': 'custom_domain.advance',
    'DELETE /api/organizations/:organizationId/custom-domains/:id': 'custom_domain.delete',
    'POST /api/v1/ci/connect': 'ci.connect.start',
    'POST /api/v1/ci/connect/web': 'ci.connect.start',
    'POST /api/v1/ci/connect/:id/complete': 'ci.connect.complete',
    'POST /api/v1/ci/connect/:id/select': 'ci.connect.select',
    'POST /api/v1/ci/connect/:id/installation': 'ci.connect.installation',
    'DELETE /api/v1/ci/connect/:id': 'ci.connect.cancel',
    'PATCH /api/v1/ci/connections/:id': 'ci.connection.update',
    'DELETE /api/v1/ci/connections/:id': 'ci.connection.delete',
    'PATCH /api/v1/ci/settings': 'ci.settings.update',
    'POST /api/box/:boxIdOrName/recover': 'box.recover',
    'POST /api/box/:boxIdOrName/attach-tickets': 'box.attach_ticket.create',
    'POST /api/api-keys': 'api_key.create',
    'DELETE /api/api-keys/:name': 'api_key.delete',
    'POST /api/organizations': 'org.create',
    'POST /api/organizations/:organizationId/leave': 'org.leave',
    'PATCH /api/organizations/:organizationId/name': 'org.rename',
    'PATCH /api/organizations/:organizationId/default-region': 'org.default_region.update',
    'PUT /api/organizations/:organizationId/experimental-config': 'org.experimental_config.update',
    'POST /api/organizations/:organizationId/invitations': 'org.invitation.create',
    'PUT /api/organizations/:organizationId/invitations/:invitationId': 'org.invitation.update',
    'POST /api/organizations/:organizationId/invitations/:invitationId/cancel': 'org.invitation.cancel',
    'POST /api/organizations/invitations/:invitationId/accept': 'org.invitation.accept',
    'POST /api/organizations/:organizationId/users/:userId/access': 'org.member.update',
    'DELETE /api/organizations/:organizationId/users/:userId': 'org.member.remove',
    'POST /api/organizations/:organizationId/roles': 'org.role.create',
    'PUT /api/organizations/:organizationId/roles/:roleId': 'org.role.update',
    'DELETE /api/organizations/:organizationId/roles/:roleId': 'org.role.delete',
    'PUT /api/organizations/:organizationId/onboarding': 'onboarding.save',
    'POST /api/organizations/:organizationId/quickstart/handoffs': 'quickstart.handoff.create',
    'PATCH /api/organizations/:organizationId/quickstart/handoffs/:requestId/copied': 'quickstart.handoff.copy',
    'POST /api/organizations/:organizationId/coupon-claims': 'coupon.claim.submit',
    'PUT /api/organizations/:organizationId/cancellation-feedback': 'billing.feedback.submit',
    'POST /api/webhooks/organizations/:organizationId/app-portal-access': 'webhook.portal.open',
  }),
)
// These requests run before the person is a member, so only a successful answer can name the organization.
// The organization on their auth context comes from a header that no guard has checked.
const organizationFromAnswer: Record<string, (answer: any) => string | undefined> = {
  'org.create': (answer) => answer?.id,
  'org.invitation.accept': (answer) => answer?.organizationId,
}
const logger = new Logger('CloudApiOperation')

/** Measures the request when its response finishes. Pass the handler's answer to the returned function. */
export function observeCloudApiOperation(
  request: Request & { user?: AuthContextType },
  response: Response,
  analytics: AnalyticsService,
  startedAt: number,
): ((answer: unknown) => void) | undefined {
  const path = request.route?.path
  if (typeof path !== 'string') return
  let operation = operations.get(request.method + ' ' + path.replace('/api/v1/:prefix/', '/api/v1/'))
  if (!operation) return
  const user = request.user
  if (!user || user.role !== SystemRole.USER || !isAuthContext(user) || !user.userId) return
  const { userId } = user
  const readOrganization = organizationFromAnswer[operation]
  let organizationId = readOrganization ? undefined : verifiedOrganizationId(user)
  if (!readOrganization && !organizationId) return

  if (operation === 'box.create' && request.body?.checkpoint_id !== undefined) operation = 'checkpoint.restore'
  const label = request.get(CustomHeaders.SOURCE.name)
  const source = delegatedSource(request) ?? (label === 'sdk' || label === 'dashboard' ? label : 'unattributed')
  const family = clientFamily(request.get('user-agent'))
  // Proxied handlers can return before the runner has supplied the HTTP result.
  const finish = () => {
    response.off('close', close)
    const status = response.statusCode
    if (status < 200 || (status >= 300 && status < 400) || status >= 600) return
    try {
      const properties: Record<string, string | number> = {
        'api.operation': operation,
        'http.status_class': Math.floor(status / 100) + 'xx',
        'http.status_code': status,
        duration_ms: Math.max(0, Date.now() - startedAt),
        'client.source': source,
        'client.family': family,
      }
      if (operation === 'volume.create') {
        const { storageBackend = 'standard' } = request.body ?? {}
        if (VOLUME_STORAGE_BACKENDS.includes(storageBackend)) properties['volume.storage_backend'] = storageBackend
      }
      analytics.capture(
        {
          event: 'cloud.api.operation',
          distinctId: userId,
          groups: organizationId ? { organization: organizationId } : undefined,
          timestamp: new Date(startedAt),
          properties,
        },
        { users: [userId], organizations: organizationId ? [organizationId] : [] },
      )
    } catch {
      logger.warn('Cloud API operation capture failed')
    }
  }
  const close = () => response.off('finish', finish)
  response.once('finish', finish)
  response.once('close', close)
  return (answer) => {
    if (readOrganization) organizationId = readOrganization(answer)
  }
}

/** The organization whose membership the guards have verified for this person. */
function verifiedOrganizationId(user: AuthContext): string | undefined {
  if (!isOrganizationAuthContext(user)) return
  const { userId, organizationId, organizationUser } = user
  if (organizationUser?.userId === userId && organizationUser.organizationId === organizationId) return organizationId
}
