/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { mkdir, rm, writeFile } from 'node:fs/promises'
import lighthouse from 'lighthouse'
import desktop from 'lighthouse/core/config/desktop-config.js'
import puppeteer from 'puppeteer-core'
import { liveSummary, readMetrics } from './lighthouse.mjs'

const consoleUrl = 'https://app.boxlite.ai/'
// An unmatched path loads the deployed application and configuration without opening hosted sign-in.
const shellUrl = consoleUrl + 'ci/dashboard-shell'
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
    const flags = { onlyCategories: ['performance', 'accessibility'], output: 'html' }
    const { lhr, report } = await lighthouse(shellUrl, flags, device === 'desktop' ? desktop : undefined, page)
    const metrics = readMetrics(lhr, device, shellUrl)
    const rendered = await page.evaluate(() => {
      const heading = document.querySelector('h1')
      return (
        heading?.checkVisibility() &&
        heading.innerText.trim() === '404' &&
        [...document.querySelectorAll('button')].some(
          (button) => button.checkVisibility() && !button.disabled && button.innerText.trim() === 'Go to Dashboard',
        )
      )
    })
    assert.ok(rendered, 'Expected the Console to render its page-not-found screen')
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
