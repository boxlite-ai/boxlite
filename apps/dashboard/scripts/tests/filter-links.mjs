/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'

const collections = {
  keys: 'API keys',
  volumes: 'volumes',
  checkpoints: 'checkpoints',
  apps: 'apps',
  domains: 'domains',
  images: 'images',
  'images/registries': 'registries',
  ci: 'runners',
  'ci/connects': 'connections',
}

export async function checkFilterLinks(browser, base) {
  const page = await browser.newPage({ reducedMotion: 'reduce' })
  const failures = []
  const check = async (route, verify) => {
    try {
      await page.goto(new URL(route, base).href)
      await verify()
    } catch (error) {
      failures.push(route + ': ' + error.message)
    }
  }
  const params = () => new URL(page.url()).searchParams
  const length = () => page.evaluate(() => history.length)
  const choose = async (label, name) => {
    await page.getByRole('combobox', { name: label }).click()
    await page.getByRole('option', { name, exact: true }).click()
  }
  try {
    for (const [route, name] of Object.entries(collections)) {
      await check(route + '?q=demo&keep=1', async () => {
        const field = page.getByLabel('Filter ' + name, { exact: true })
        assert.equal(await field.inputValue(), 'demo')
        const before = await length()
        await field.fill('a & b')
        await page.waitForURL((url) => url.searchParams.get('q') === 'a & b')
        await page.reload()
        assert.equal(await field.inputValue(), 'a & b')
        await field.clear()
        await page.waitForURL((url) => !url.searchParams.has('q'))
        assert.equal(params().get('keep'), '1')
        assert.equal(await length(), before)
      })
    }
    await check('images/registries?connect=ghcr.io&q=gh&keep=1', async () => {
      await page.getByRole('dialog').waitFor()
      await page.waitForURL((url) => !url.searchParams.has('connect'))
      assert.equal(params().get('keep'), '1')
      assert.equal(params().get('q'), 'gh')
    })
    await check('audit?targetType=box', async () => {
      await page.getByTitle('Next', { exact: true }).click()
      await page.getByText(/Page 2 of/).waitFor()
      assert.equal(await page.getByRole('combobox', { name: 'Resource type' }).innerText(), 'Box')
      await choose('Action', 'Started')
      await page.getByText(/Page 1 of/).waitFor()
      await page.waitForURL((url) => url.searchParams.get('action') === 'start')
      assert.equal(params().has('cursor'), false)
    })
    await check('audit?targetType=box&action=start&targetId=abc&keep=1', async () => {
      const type = page.getByRole('combobox', { name: 'Resource type' })
      assert.equal(await type.innerText(), 'Box')
      const id = page.getByLabel('Resource ID')
      assert.equal(await id.inputValue(), 'abc')
      await id.fill('xyz')
      await page.waitForURL((url) => url.searchParams.get('targetId') === 'xyz')
      await choose('Resource type', 'Volume')
      await page.waitForURL((url) => url.searchParams.get('targetType') === 'volume')
      assert.equal(params().has('action') || params().has('targetId'), false)
      await page.goBack()
      await page.getByRole('combobox', { name: 'Action' }).getByText('Started').waitFor()
      assert.equal(await id.inputValue(), 'xyz')
      await choose('Resource type', 'All resources')
      await page.waitForURL((url) => url.search === '?keep=1')
      await page.getByRole('button', { name: 'Select date range' }).click()
      await page.getByRole('button', { name: 'Last 1 hour', exact: true }).click()
      await page.waitForURL((url) => url.searchParams.has('from') && url.searchParams.has('to'))
      await page.goBack()
      await page.getByRole('button', { name: 'Select date range' }).waitFor()
    })
    await check('boxes/mock-box-running/audit?q=work&box=first&action=delete', async () => {
      const action = page.getByRole('combobox', { name: 'Action' })
      assert.equal(await action.innerText(), 'All actions')
      await choose('Action', 'Started')
      await action.getByText('Started').waitFor()
      assert.equal(params().toString(), 'q=work&box=first&action=delete')
    })
    for (const [route, ready, title] of [
      ['quickstart', 'pip install', 'Quickstart'],
      ['apps/demo-shop', 'Deploy the storefront', 'demo-shop'],
    ]) {
      await check(route, async () => {
        await page.getByText(ready, { exact: false }).first().waitFor()
        assert.equal(await page.title(), title + ' · BoxLite')
      })
    }
    await page.setViewportSize({ width: 375, height: 812 })
    for (const control of ['%0D', '%0A']) {
      await check('audit?targetType=box&targetId=a' + control + 'b', async () => {
        await page.getByRole('combobox', { name: 'Resource type' }).waitFor()
        assert.deepEqual(await page.getByLabel('Resource ID').evaluateAll((fields) => fields.map((f) => f.value)), [''])
      })
    }
    for (const option of ['from', 'to', 'reversed']) {
      await check('audit?keep=' + option, async () => {
        await page.getByRole('button', { name: 'Select date range' }).click()
        const apply = page.getByRole('button', { name: 'Apply time range' })
        const times = page.locator('input[type="time"]')
        if (option === 'reversed') {
          await times.first().fill('17:00:00')
          await times.last().fill('08:00:00')
        } else {
          await (option === 'from' ? times.first() : times.last()).clear()
        }
        assert.ok(await apply.isDisabled(), 'Invalid times must disable Apply')
        await times.first().fill('08:00:00')
        await times.last().fill('17:00:00')
        await apply.click()
        await page.waitForURL((url) => url.searchParams.has('from') && url.searchParams.has('to'))
        assert.equal(params().get('keep'), option)
      })
    }
    await check('audit', async () => {
      await page.getByRole('button', { name: 'Select date range' }).click()
      const apply = page.getByRole('button', { name: 'Apply time range' })
      await apply.scrollIntoViewIfNeeded()
      const bounds = await apply.boundingBox()
      assert.ok(bounds.x >= 0 && bounds.x + bounds.width <= 375, 'Apply must fit on a phone')
    })
    assert.deepEqual(failures, [])
  } finally {
    await page.close()
  }
}
