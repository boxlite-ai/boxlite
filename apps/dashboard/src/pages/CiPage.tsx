/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { Link } from 'react-router-dom'
import { CiJobSetup } from '@/components/ci/CiJobSetup'
import { ConnectsPanel } from '@/components/ci/ConnectsPanel'
import { RunnersPanel } from '@/components/ci/RunnersPanel'
import { TabIcon } from '@/components/ui/TabIcon'
import { TabsNav, TabsNavLink } from '@/components/ui/tabs'
import { RoutePath } from '@/enums/RoutePath'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { usePageTitle } from '@/hooks/usePageTitle'

export default function CiPage({ tab }: { tab: 'runners' | 'connects' }) {
  usePageTitle(tab === 'connects' ? 'GitHub connections · CI' : 'Runners · CI')
  const { selectedOrganization } = useSelectedOrganization()
  if (!selectedOrganization) return null
  return (
    <div className="page-container resource-inventory">
      <header className="resource-page-header">
        <h1 className="resource-title">CI</h1>
        <CiJobSetup key={selectedOrganization.id} label="How to run a job" />
      </header>
      <TabsNav aria-label="CI views" className="mb-4">
        <TabsNavLink active={tab === 'runners'} asChild>
          <Link to={RoutePath.CI}>
            <TabIcon name="boxes" />
            Runners
          </Link>
        </TabsNavLink>
        <TabsNavLink active={tab === 'connects'} asChild>
          <Link to={RoutePath.CI_CONNECTS}>
            <TabIcon name="github" />
            GitHub connections
          </Link>
        </TabsNavLink>
      </TabsNav>
      <div className="flex min-h-0 flex-1 flex-col">
        {tab === 'runners' ? (
          <RunnersPanel key={selectedOrganization.id} />
        ) : (
          <ConnectsPanel key={selectedOrganization.id} />
        )}
      </div>
    </div>
  )
}
