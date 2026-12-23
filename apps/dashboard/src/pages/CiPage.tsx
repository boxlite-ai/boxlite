/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useNavigate } from 'react-router-dom'
import { CiJobSetup } from '@/components/ci/CiJobSetup'
import { ConnectsPanel } from '@/components/ci/ConnectsPanel'
import { RunnersPanel } from '@/components/ci/RunnersPanel'
import { TabIcon } from '@/components/ui/TabIcon'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { RoutePath } from '@/enums/RoutePath'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { usePageTitle } from '@/hooks/usePageTitle'

export default function CiPage({ tab }: { tab: 'runners' | 'connects' }) {
  usePageTitle(tab === 'connects' ? 'GitHub connections · CI' : 'Runners · CI')
  const navigate = useNavigate()
  const { selectedOrganization } = useSelectedOrganization()
  if (!selectedOrganization) return null
  return (
    <div className="page-container resource-inventory">
      <header className="resource-page-header">
        <h1 className="resource-title">CI</h1>
        <CiJobSetup key={selectedOrganization.id} label="How to run a job" />
      </header>
      <Tabs
        value={tab}
        onValueChange={(value) => navigate(value === 'connects' ? RoutePath.CI_CONNECTS : RoutePath.CI)}
        className="flex min-h-0 flex-1 flex-col gap-0"
      >
        <TabsList
          variant="underline"
          aria-label="CI views"
          className="mb-4 w-full justify-start border-b border-border"
        >
          <TabsTrigger value="runners">
            <TabIcon name="boxes" />
            Runners
          </TabsTrigger>
          <TabsTrigger value="connects">
            <TabIcon name="github" />
            GitHub connections
          </TabsTrigger>
        </TabsList>
        <TabsContent
          value="runners"
          className="m-0 min-h-0 flex-1 data-[state=active]:flex data-[state=active]:flex-col"
        >
          <RunnersPanel key={selectedOrganization.id} />
        </TabsContent>
        <TabsContent
          value="connects"
          className="m-0 min-h-0 flex-1 data-[state=active]:flex data-[state=active]:flex-col"
        >
          <ConnectsPanel key={selectedOrganization.id} />
        </TabsContent>
      </Tabs>
    </div>
  )
}
