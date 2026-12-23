/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { mkdir, rm, writeFile } from 'node:fs/promises'
import lighthouse from 'lighthouse'
import desktop from 'lighthouse/core/config/desktop-config.js'
import puppeteer from 'puppeteer-core'
import { liveSummary, readMetrics } from './lighthouse.mjs'

const consoleUrl = 'https://app.boxlite.ai/'
const devices = process.env.DEVICE ? [process.env.DEVICE] : ['mobile', 'desktop']

// Discard this anonymous browser before collecting reports. Authorization URLs carry transient state.
async function checkHandoff() {
  const browser = await puppeteer.launch({ channel: 'chrome' })
  try {
    const page = await browser.newPage()
    const handoff = page.waitForRequest((request) => {
      if (!request.isNavigationRequest() || request.frame() !== page.mainFrame()) return false
      const url = new URL(request.url())
      return url.origin === 'https://auth.boxlite.ai' && url.pathname === '/authorize'
    })
    // Releases with the legal notice require one explicit action before starting sign-in.
    const notice = page.waitForSelector('main button::-p-text(Continue to BoxLite)', { visible: true })
    const [button] = await Promise.all([
      Promise.race([handoff.then(() => null), notice]),
      page.goto(consoleUrl + 'dashboard/boxes', { waitUntil: 'domcontentloaded' }),
    ])
    if (button && page.url() === consoleUrl) await button.click()
    await handoff
  } catch {
    throw new Error('The Boxes link did not start authorization at the production issuer')
  } finally {
    await browser.close()
  }
}

async function measure(device, output, run) {
  const browser = await puppeteer.launch({ channel: 'chrome' })
  try {
    const page = await browser.newPage()
    // The Console checks this per-tab intent before starting automatic sign-in.
    await page.evaluateOnNewDocument((url) => {
      if (location.href === url) {
        sessionStorage.setItem('boxlite-just-logged-out', JSON.stringify({ signedOut: true, returnTo: '/dashboard' }))
      }
    }, consoleUrl)
    const flags = { onlyCategories: ['performance', 'accessibility'], output: 'html' }
    const { lhr, report } = await lighthouse(consoleUrl, flags, device === 'desktop' ? desktop : undefined, page)
    const metrics = readMetrics(lhr, device, consoleUrl)
    const signedOut = await page.evaluate(() => {
      const heading = document.querySelector('main h1')
      return (
        heading?.checkVisibility() &&
        heading.innerText.trim() === 'Sign in to BoxLite' &&
        !document.querySelector('[role="alert"]') &&
        [...document.querySelectorAll('main button')].some(
          (button) =>
            button.checkVisibility() &&
            !button.disabled &&
            ['Sign in', 'Continue to BoxLite'].includes(button.innerText.trim()),
        )
      )
    })
    assert.ok(signedOut, 'Expected the signed-out Console')
    await writeFile(new URL(`run-${run}.html`, output), report)
    await writeFile(new URL(`run-${run}.json`, output), JSON.stringify(lhr))
    return metrics
  } finally {
    await browser.close()
  }
}

for (const device of devices) {
  assert.ok(['mobile', 'desktop'].includes(device), 'DEVICE must be mobile or desktop')
  const output = new URL(`../../../target/dashboard-production/${device}/`, import.meta.url)
  await rm(output, { recursive: true, force: true })
  await mkdir(output, { recursive: true })
  await checkHandoff()
  const samples = []
  for (let run = 1; run <= 3; run++) samples.push(await measure(device, output, run))
  const summary = liveSummary(samples)
  await writeFile(new URL('summary.json', output), JSON.stringify(summary, null, 2))
  console.log(device, summary.medians)
  for (const key of summary.warnings) console.warn(`::warning::${device} exceeded the dashboard budget for ${key}`)
}
