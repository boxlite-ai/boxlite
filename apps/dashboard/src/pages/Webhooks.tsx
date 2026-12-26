/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { PageContent, PageHeader, PageLayout, PageTitle } from '@/components/PageLayout'
import { WebhookSettings } from '@/components/Webhooks/WebhookSettings'
import { RoutePath } from '@/enums/RoutePath'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useWebhookAccess } from '@/hooks/useWebhookAccess'
import { Navigate } from 'react-router-dom'

export default function Webhooks() {
  usePageTitle('Webhooks')
  const { organizationId, loading } = useWebhookAccess()
  if (loading) return null
  if (!organizationId) return <Navigate to={RoutePath.BOXES} replace />
  return (
    <PageLayout>
      <PageHeader>
        <PageTitle>Webhooks</PageTitle>
      </PageHeader>
      <PageContent>
        <WebhookSettings key={organizationId} organizationId={organizationId} />
      </PageContent>
    </PageLayout>
  )
}
