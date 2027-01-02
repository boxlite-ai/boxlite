/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { TabIcon } from '@/components/ui/TabIcon'
import { ImageCatalog } from '@/components/images/ImageCatalog'
import { RegistriesPanel } from '@/components/images/RegistriesPanel'
import { TabsNav, TabsNavLink } from '@/components/ui/tabs'
import { RoutePath } from '@/enums/RoutePath'
import { BOXLITE_CUSTOM_IMAGE_DOCS_URL } from '@/constants/ExternalLinks'
import React, { useState } from 'react'
import { Link, useLocation } from 'react-router-dom'
import { usePageTitle } from '@/hooks/usePageTitle'

export type ImagesTab = 'images' | 'registries'

/**
 * Images, and the private registries boxes may pull them from.
 *
 * The two are one page with two tabs: a reader who needs a private image is
 * already here, and the API nests registries under images the same way. Each
 * tab links to its own route, so it opens in a new browser tab and a box's pull
 * error can point straight to the second one.
 */
const Images: React.FC<{ tab: ImagesTab }> = ({ tab }) => {
  usePageTitle(tab === 'registries' ? 'Private registries' : 'Images')
  const { search } = useLocation()
  const [showImageHelp, setShowImageHelp] = useState(false)

  return (
    <div className="page-container resource-inventory">
      <header className="resource-page-header">
        <h1 className="resource-title">Images</h1>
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
        <TabsNav aria-label="Image views">
          <TabsNavLink active={tab === 'images'} asChild>
            <Link to={RoutePath.IMAGES}>
              <TabIcon name="images" />
              Images
            </Link>
          </TabsNavLink>
          <TabsNavLink active={tab === 'registries'} asChild>
            <Link to={`${RoutePath.IMAGE_REGISTRIES}${search}`}>
              <TabIcon name="registries" />
              Private registries
            </Link>
          </TabsNavLink>
        </TabsNav>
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
              <Link
                to={`${RoutePath.IMAGE_REGISTRIES}${search}`}
                className="text-foreground underline underline-offset-4"
              >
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

      <div className="flex min-h-0 flex-1 flex-col">{tab === 'images' ? <ImageCatalog /> : <RegistriesPanel />}</div>
    </div>
  )
}

export default Images
