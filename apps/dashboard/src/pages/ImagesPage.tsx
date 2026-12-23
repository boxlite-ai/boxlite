/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { TabIcon } from '@/components/ui/TabIcon'
import { ImageCatalog } from '@/components/images/ImageCatalog'
import { RegistriesPanel } from '@/components/images/RegistriesPanel'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { RoutePath } from '@/enums/RoutePath'
import { BOXLITE_CUSTOM_IMAGE_DOCS_URL } from '@/constants/ExternalLinks'
import React, { useState } from 'react'
import { Link, useLocation, useNavigate } from 'react-router-dom'
import { usePageTitle } from '@/hooks/usePageTitle'

export type ImagesTab = 'images' | 'registries'

/**
 * Images, and the private registries boxes may pull them from.
 *
 * The two are one page with two tabs: a reader who needs a private image is
 * already here, and the API nests registries under images the same way. Each
 * tab is a route, so a box's pull error can link straight to the second one.
 */
const Images: React.FC<{ tab: ImagesTab }> = ({ tab }) => {
  const title = tab === 'registries' ? 'Private registries' : 'Images'
  usePageTitle(title)
  const navigate = useNavigate()
  const { search } = useLocation()
  const registryParams = new URLSearchParams(search)
  registryParams.delete('q')
  const registryLink = RoutePath.IMAGE_REGISTRIES + (registryParams.size ? '?' + registryParams : '')
  const [showImageHelp, setShowImageHelp] = useState(false)

  return (
    <Tabs
      className="page-container resource-inventory gap-0"
      value={tab}
      onValueChange={(value) => navigate(value === 'registries' ? registryLink : RoutePath.IMAGES)}
    >
      <header className="resource-page-header">
        <h1 className="resource-title">{title}</h1>
        {tab === 'images' && (
          <button
            type="button"
            aria-expanded={showImageHelp}
            aria-controls="image-add-guide"
            onClick={() => setShowImageHelp((open) => !open)}
            className="resource-guide-link min-h-6 text-body"
          >
            How to add an image {showImageHelp ? '−' : '+'}
          </button>
        )}
        <TabsList variant="underline" aria-label="Image views" className="w-full md:hidden">
          <TabsTrigger value="images">
            <TabIcon name="images" />
            Images
          </TabsTrigger>
          <TabsTrigger value="registries">
            <TabIcon name="registries" />
            Private registries
          </TabsTrigger>
        </TabsList>
      </header>

      {tab === 'images' && (
        <div
          id="image-add-guide"
          hidden={!showImageHelp}
          className="mb-5 border-l border-border pl-3 text-body leading-relaxed text-muted-foreground"
        >
          <ol className="list-inside list-decimal space-y-1">
            <li>
              For a private image, connect its registry in{' '}
              <Link to={registryLink} className="text-foreground underline underline-offset-4">
                Private registries
              </Link>
              . Public images need no credentials.
            </li>
            <li>
              On the Boxes page, choose New Box and enter your container image reference. Box creation permission is
              required.
            </li>
            <li>The image appears here after the Box starts successfully.</li>
          </ol>
          <a
            href={BOXLITE_CUSTOM_IMAGE_DOCS_URL}
            target="_blank"
            rel="noopener noreferrer"
            className="resource-guide-link mt-2 inline-block"
          >
            Use your own image ↗
          </a>
        </div>
      )}

      <TabsContent value={tab} className="flex min-h-0 flex-col" tabIndex={-1}>
        {tab === 'images' ? <ImageCatalog /> : <RegistriesPanel />}
      </TabsContent>
    </Tabs>
  )
}

export default Images
