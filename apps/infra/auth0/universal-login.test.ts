// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { chmodSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { delimiter, join } from 'node:path'
import { PassThrough } from 'node:stream'
import test from 'node:test'

import { Auth0ManagementCli } from './management-cli.js'
import { parseUniversalLoginArgs, renderPreview, runUniversalLoginCommand } from './universal-login-command.js'
import {
  FileBrandingSource,
  HttpBrandingVerifier,
  PartialApplyError,
  UniversalLoginBranding,
  type Auth0BrandingGateway,
  type BrandingTarget,
  type BrandingSource,
  type JsonObject,
  type LoadedBranding,
  type PromptText,
} from './universal-login.js'

const TARGET = {
  stage: 'dev',
  stackOrigin: 'https://dev.example.com',
  apiOrigin: 'https://api.dev.example.com',
  publicOidcIssuer: 'https://auth.dev.example.com/',
  auth0TenantDomain: 'tenant.us.auth0.com',
}

const THEME = {
  colors: { page_background: '#13161B' },
  fonts: { font_url: 'https://dev.example.com/auth0/font-d59386e0.woff2' },
  widget: { logo_url: 'https://dev.example.com/auth0/logo-d59386e0.png' },
} satisfies JsonObject

const TENANT = { picture_url: 'https://dev.example.com/auth0/tenant-logo.png' } satisfies JsonObject

const PROMPTS: PromptText[] = [
  { prompt: 'login', language: 'en', text: { login: { title: 'Welcome back' } } },
  { prompt: 'signup', language: 'en', text: { signup: { title: 'Welcome to BoxLite' } } },
]

function loaded(sourceDigest = 'source-1'): LoadedBranding {
  return {
    target: TARGET,
    theme: THEME,
    tenant: TENANT,
    prompts: PROMPTS,
    assetUrls: [THEME.widget.logo_url, THEME.fonts.font_url, TENANT.picture_url],
    sourceDigest,
  }
}

class MemorySource implements BrandingSource {
  current = loaded()

  async load(stage: string) {
    assert.equal(stage, 'dev')
    return structuredClone(this.current)
  }
}

class MemoryGateway implements Auth0BrandingGateway {
  theme: JsonObject | null = {
    themeId: 'thm_1',
    colors: { page_background: '#ffffff' },
    fonts: THEME.fonts,
    widget: THEME.widget,
  }
  tenantSettings: JsonObject = {
    picture_url: 'https://dev.example.com/auth0/previous-tenant-logo.png',
    flags: { enable_public_signup_user_exists_error: false },
  }
  prompts = new Map(PROMPTS.map(({ prompt, language }) => [`${prompt}/${language}`, {}]))
  events: string[] = []
  failPrompt: string | undefined
  partialPrompt: JsonObject | undefined

  async getDefaultTheme() {
    this.events.push('read:theme')
    return structuredClone(this.theme)
  }

  async getTenantSettings() {
    this.events.push('read:tenant')
    return structuredClone(this.tenantSettings)
  }

  async updateTenantSettings(_target: BrandingTarget, settings: JsonObject) {
    this.events.push('write:tenant')
    this.tenantSettings = { ...this.tenantSettings, ...structuredClone(settings) }
  }

  async createTheme(_target: BrandingTarget, theme: JsonObject) {
    this.events.push('write:theme:create')
    this.theme = { themeId: 'thm_new', ...structuredClone(theme) }
  }

  async updateTheme(_target: BrandingTarget, themeId: string, theme: JsonObject) {
    this.events.push(`write:theme:${themeId}`)
    this.theme = { themeId, ...structuredClone(theme) }
  }

  async getPromptText(_target: BrandingTarget, prompt: string, language: string) {
    this.events.push(`read:${prompt}/${language}`)
    return structuredClone(this.prompts.get(`${prompt}/${language}`) ?? {})
  }

  async putPromptText(_target: BrandingTarget, prompt: string, language: string, text: JsonObject) {
    this.events.push(`write:${prompt}/${language}`)
    if (this.failPrompt === prompt) {
      if (this.partialPrompt) this.prompts.set(`${prompt}/${language}`, structuredClone(this.partialPrompt))
      throw new Error(`failed ${prompt}`)
    }
    this.prompts.set(`${prompt}/${language}`, structuredClone(text))
  }
}

function service(source = new MemorySource(), gateway = new MemoryGateway()) {
  const verified: string[] = []
  const branding = new UniversalLoginBranding({
    source,
    gateway,
    verifier: {
      async verify(target, assetUrls) {
        verified.push(target.stage, ...assetUrls)
        return ['stack identity', 'OIDC issuer', ...assetUrls.map((url) => `asset ${url}`)]
      },
    },
  })
  return { branding, source, gateway, verified }
}

test('preview validates the target and returns deterministic typed changes without writing', async () => {
  const { branding, gateway, verified } = service()
  const prepared = await branding.prepare('dev')

  assert.deepEqual(
    prepared.changes.map((change) => change.resource),
    ['theme', 'tenant', 'prompt:login/en', 'prompt:signup/en'],
  )
  assert.deepEqual(gateway.events, ['read:theme', 'read:tenant', 'read:login/en', 'read:signup/en'])
  assert.deepEqual(verified, ['dev', THEME.widget.logo_url, THEME.fonts.font_url, TENANT.picture_url])
})

test('apply refuses changed local input before its first write', async () => {
  const { branding, source, gateway } = service()
  const prepared = await branding.prepare('dev')
  source.current.sourceDigest = 'source-2'
  gateway.events.length = 0

  await assert.rejects(() => branding.apply(prepared), /local branding files changed since preview/)
  assert.equal(
    gateway.events.some((event) => event.startsWith('write:')),
    false,
  )
})

test('apply refuses changed remote state before its first write', async () => {
  const { branding, gateway } = service()
  const prepared = await branding.prepare('dev')
  gateway.theme = { ...gateway.theme, colors: { page_background: '#000000' } }
  gateway.events.length = 0

  await assert.rejects(() => branding.apply(prepared), /Auth0 state changed since preview/)
  assert.equal(
    gateway.events.some((event) => event.startsWith('write:')),
    false,
  )
})

test('apply writes in deterministic order and reads every resource back', async () => {
  const { branding, gateway } = service()
  const prepared = await branding.prepare('dev')
  gateway.events.length = 0

  const report = await branding.apply(prepared)

  assert.deepEqual(report.applied, ['theme', 'tenant', 'prompt:login/en', 'prompt:signup/en'])
  assert.deepEqual(gateway.events.slice(-8), [
    'write:theme:thm_1',
    'read:theme',
    'write:tenant',
    'read:tenant',
    'write:login/en',
    'read:login/en',
    'write:signup/en',
    'read:signup/en',
  ])
})

test('a fresh tenant creates its theme before applying prompt text', async () => {
  const gateway = new MemoryGateway()
  gateway.theme = null
  const { branding } = service(new MemorySource(), gateway)
  const prepared = await branding.prepare('dev')
  assert.equal(prepared.changes[0].kind, 'theme')
  assert.equal(prepared.changes[0].kind === 'theme' && prepared.changes[0].action, 'create')

  gateway.events.length = 0
  await branding.apply(prepared)
  assert.equal(gateway.events.includes('write:theme:create'), true)
})

test('a failed write reports applied, unknown, and pending resources', async () => {
  const { branding, gateway } = service()
  const prepared = await branding.prepare('dev')
  gateway.failPrompt = 'login'

  await assert.rejects(
    () => branding.apply(prepared),
    (error: unknown) => {
      assert.ok(error instanceof PartialApplyError)
      assert.deepEqual(error.applied, ['theme', 'tenant'])
      assert.deepEqual(error.unknown, [])
      assert.deepEqual(error.pending, ['prompt:login/en', 'prompt:signup/en'])
      return true
    },
  )
})

test('a failed write with partially changed readback reports the resource as unknown', async () => {
  const { branding, gateway } = service()
  const prepared = await branding.prepare('dev')
  gateway.failPrompt = 'login'
  gateway.partialPrompt = { login: { title: 'partially applied' } }

  await assert.rejects(
    () => branding.apply(prepared),
    (error: unknown) => {
      assert.ok(error instanceof PartialApplyError)
      assert.deepEqual(error.applied, ['theme', 'tenant'])
      assert.deepEqual(error.unknown, ['prompt:login/en'])
      assert.deepEqual(error.pending, ['prompt:signup/en'])
      return true
    },
  )
})

test('an interrupt stops before the next write and reports the completed readback', async () => {
  const gateway = new MemoryGateway()
  const controller = new AbortController()
  const updateTheme = gateway.updateTheme.bind(gateway)
  gateway.updateTheme = async (...args) => {
    await updateTheme(...args)
    controller.abort(new Error('operator interrupted'))
  }
  const { branding } = service(new MemorySource(), gateway)
  const prepared = await branding.prepare('dev')

  await assert.rejects(
    () => branding.apply(prepared, controller.signal),
    (error: unknown) => {
      assert.ok(error instanceof PartialApplyError)
      assert.deepEqual(error.applied, ['theme'])
      assert.deepEqual(error.unknown, [])
      assert.deepEqual(error.pending, ['tenant', 'prompt:login/en', 'prompt:signup/en'])
      return true
    },
  )
})

test('the file source discovers one complete prompt document per language and prompt', async () => {
  const root = mkdtempSync(join(tmpdir(), 'boxlite-auth0-branding-'))
  try {
    mkdirSync(join(root, 'branding', 'prompts', 'en'), { recursive: true })
    writeFileSync(
      join(root, 'targets.json'),
      JSON.stringify({
        dev: {
          stackOrigin: TARGET.stackOrigin,
          apiOrigin: TARGET.apiOrigin,
          publicOidcIssuer: TARGET.publicOidcIssuer,
          auth0TenantDomain: TARGET.auth0TenantDomain,
        },
      }),
    )
    const theme = JSON.parse(readFileSync(join(import.meta.dirname, 'branding/theme.json'), 'utf8'))
    theme.widget.logo_url = '/auth0/logo-d59386e0.png'
    writeFileSync(join(root, 'branding', 'theme.json'), JSON.stringify(theme))
    writeFileSync(join(root, 'branding', 'tenant.json'), JSON.stringify({ picture_url: '/auth0/tenant-logo.png' }))
    writeFileSync(join(root, 'branding', 'prompts', 'en', 'login.json'), JSON.stringify(PROMPTS[0].text))
    writeFileSync(join(root, 'branding', 'prompts', 'en', 'signup.json'), JSON.stringify(PROMPTS[1].text))

    const source = new FileBrandingSource(root)
    const result = await source.load('dev')
    assert.deepEqual(result.prompts, PROMPTS)
    assert.deepEqual(result.tenant, TENANT)
    const font = new URL(String((result.theme.fonts as JsonObject).font_url))
    assert.equal(font.origin, TARGET.stackOrigin)
    assert.match(font.pathname, /^\/auth0\/[\w-]+-[a-f0-9]{8}\.woff2$/)
    assert.deepEqual(result.assetUrls, [THEME.widget.logo_url, font.href, TENANT.picture_url])

    writeFileSync(join(root, 'branding', 'tenant.json'), JSON.stringify({ picture_url: '/auth0/x.png', flags: {} }))
    await assert.rejects(() => source.load('dev'), /manages only picture_url; remove flags/)
    writeFileSync(join(root, 'branding', 'tenant.json'), JSON.stringify({ picture_url: '/auth0/tenant-logo.png' }))

    const firstDigest = result.sourceDigest
    writeFileSync(
      join(root, 'branding', 'prompts', 'en', 'login.json'),
      JSON.stringify({ login: { title: 'Changed after preview' } }),
    )
    assert.notEqual((await source.load('dev')).sourceDigest, firstDigest)
    for (const text of [{ 'wrong/screen': { title: 'Hello' } }, { login: { title: '<b>Hello</b>' } }]) {
      writeFileSync(join(root, 'branding', 'prompts', 'en', 'login.json'), JSON.stringify(text))
      await assert.rejects(source.load('dev'), /invalid/)
    }
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test('the checked-in stage source resolves its own tenant and branding assets', async () => {
  const source = await new FileBrandingSource().load('stage')
  assert.deepEqual(source.target, {
    stage: 'stage',
    stackOrigin: 'https://stage.boxlite.ai',
    apiOrigin: 'https://api.stage.boxlite.ai',
    publicOidcIssuer: 'https://auth.stage.boxlite.ai/',
    auth0TenantDomain: 'boxlite-stage.us.auth0.com',
  })
  assert.ok(source.assetUrls.length > 0)
  for (const url of source.assetUrls) assert.equal(new URL(url).origin, source.target.stackOrigin)
  const dev = await new FileBrandingSource().load('dev')
  assert.deepEqual(source.prompts, dev.prompts)
  assert.deepEqual(
    source.assetUrls.map((url) => new URL(url).pathname),
    dev.assetUrls.map((url) => new URL(url).pathname),
  )
  const prod = await new FileBrandingSource().load('prod')
  assert.deepEqual(prod.target, {
    stage: 'prod',
    stackOrigin: 'https://app.boxlite.ai',
    apiOrigin: 'https://api.boxlite.ai',
    publicOidcIssuer: 'https://auth.boxlite.ai/',
    auth0TenantDomain: 'boxlite.us.auth0.com',
  })
})

test('the checked-in source binds dev to the reviewed stack, issuer, tenant, and copy', async () => {
  const source = await new FileBrandingSource().load('dev')
  assert.deepEqual(source.target, {
    stage: 'dev',
    stackOrigin: 'https://dev.boxlite.ai',
    apiOrigin: 'https://api.dev.boxlite.ai',
    publicOidcIssuer: 'https://auth.dev.boxlite.ai/',
    auth0TenantDomain: 'dev-j60pjpmu6neaeaga.us.auth0.com',
  })
  assert.equal(
    source.theme.widget && (source.theme.widget as JsonObject).logo_url,
    'https://dev.boxlite.ai/auth0/scout-774b20cf.png',
  )
  const copy = new Map(source.prompts.map((prompt) => [prompt.prompt, prompt.text]))
  for (const [prompt, heading] of [
    ['login', 'Sign in to BoxLite'],
    ['signup', 'Create your BoxLite account'],
  ]) {
    for (const screen of [prompt, prompt + '-id']) {
      const content = copy.get(screen)?.[screen] as JsonObject
      assert.equal(content.title, heading)
      assert.equal(content.description, '\u200b')
      if (screen.endsWith('-id')) assert.equal(content.buttonText, 'Continue with email')
    }
  }
  assert.equal(source.tenant.picture_url, 'https://dev.boxlite.ai/auth0/boxlite-black-c4762aa9.png')
  assert.equal('_comment' in source.theme, false)
  assert.equal('_comment' in source.tenant, false)
})

test('the checked-in prod target checks stack identity on the prod API host', async () => {
  const { target } = await new FileBrandingSource().load('prod')
  const calls: string[] = []
  const verifier = new HttpBrandingVerifier({
    fetch: async (input) => {
      calls.push(String(input))
      return Response.json({ dashboardUrl: target.stackOrigin, oidc: { issuer: target.publicOidcIssuer } })
    },
  })

  assert.deepEqual(await verifier.verify(target, []), ['stack identity', 'OIDC issuer'])
  assert.deepEqual(calls, ['https://api.boxlite.ai/api/config'])
})

test('the mail and README logos ship at 2x and the compact Scout at 4x', async () => {
  const apps = join(import.meta.dirname, '..', '..')
  const source = await new FileBrandingSource().load('dev')
  const widget = source.theme.widget as JsonObject
  const publicFile = (url: string) => join(apps, 'dashboard', 'public', new URL(url).pathname)
  const pngSize = (file: string) => {
    const png = readFileSync(file)
    assert.equal(png.toString('ascii', 12, 16), 'IHDR', file)
    return [png.readUInt32BE(16), png.readUInt32BE(20)]
  }

  assert.deepEqual(pngSize(publicFile(String(source.tenant.picture_url))), [206, 64])
  assert.deepEqual(pngSize(publicFile(String(widget.logo_url))), [192, 192])
  assert.equal(widget.logo_height, 48)
  for (const mode of ['light', 'dark']) {
    const banner = join(apps, '..', '.github', 'assets', `boxlite-banner-${mode}.png`)
    assert.deepEqual(pngSize(banner), [1120, 284], mode)
  }
})

test('the dashboard ships only the documented content-addressed Auth0 assets', () => {
  const root = join(import.meta.dirname, '..', '..', 'dashboard', 'public', 'auth0')
  const expectedHashes = {
    'scout-774b20cf.png': '774b20cf6ccde06ee10da9f3ecfb40811f9b0905ad195aed59a9ea279c49a371',
    'IBM-Plex-OFL-d741e57d.txt': 'd741e57d5f865e294df801f96b7b5161a88b211df65887e4358d271c9fc5fb4f',
    'boxlite-black-c4762aa9.png': 'c4762aa9541b9d32c69be3de58be5108ee6ba2fe0bd0827f48326040be37f609',
    'boxlite-black-3f7875da.png': '3f7875daa9a48723b208f68ac5bc59ed3d98c8d018443207ba16784ad5ccb656',
    'boxlite-light-160fe74b.png': '160fe74b24a912007962daaa31079a2f32af1d4425a50ef1b26c28373bc3576a',
    'boxlite-light-e912d3c8.png': 'e912d3c8c795ff341e94906af378b395f3c4bfd35e8e0259732374c8cff47100',
    'boxlite-link-9100f302.png': '9100f3022e150b75abd0f5803cf373fd5c728d705a341c9903d918aba35ce83d',
    'github-invertocat-white-ccd84c89.svg': 'ccd84c89b1056345608fc3489357f8acc7397e49a3cdc2d418b6c8016911d47b',
    'ibm-plex-mono-400-ba204497.woff2': 'ba204497f16b6d334cee9d1e963a831b73e3a56e1d6300a8489d18df7214b350',
    'manrope-8c2def02.woff2': '8c2def024c1bf31aacf3624ae3c4d701269b4ec3dc765c04830839f0d36b2d9e',
    'Manrope-OFL-d6a309fc.txt': 'd6a309fcfb963d329a93baf9df66fa5f3c23a4be2b5f67edf24d6cafecde12ac',
  }
  assert.deepEqual(readdirSync(root).sort(), Object.keys(expectedHashes).sort())
  for (const [fileName, expectedHash] of Object.entries(expectedHashes)) {
    const actualHash = createHash('sha256')
      .update(readFileSync(join(root, fileName)))
      .digest('hex')
    assert.equal(actualHash, expectedHash, fileName)
    assert.match(fileName.toLowerCase(), new RegExp(expectedHash.slice(0, 8)), fileName)
  }
})

test('the HTTP verifier checks live stack identity before CORS-enabled assets', async () => {
  const calls: string[] = []
  const verifier = new HttpBrandingVerifier({
    fetch: async (input, init) => {
      const url = String(input)
      calls.push(url)
      if (url.endsWith('/api/config')) {
        return Response.json({ dashboardUrl: TARGET.stackOrigin, oidc: { issuer: TARGET.publicOidcIssuer } })
      }
      assert.equal(new Headers(init?.headers).get('origin'), 'https://auth.dev.example.com')
      return new Response('asset', {
        headers: {
          'access-control-allow-origin': '*',
          'content-type': url.endsWith('.png') ? 'image/png' : 'font/woff2',
        },
      })
    },
  })

  assert.deepEqual(await verifier.verify(TARGET, [THEME.widget.logo_url, THEME.fonts.font_url]), [
    'stack identity',
    'OIDC issuer',
    `asset ${THEME.widget.logo_url}`,
    `asset ${THEME.fonts.font_url}`,
  ])
  assert.deepEqual(calls, ['https://api.dev.example.com/api/config', THEME.widget.logo_url, THEME.fonts.font_url])
})

test('the HTTP verifier rejects a mismatched live issuer before probing assets', async () => {
  const calls: string[] = []
  const verifier = new HttpBrandingVerifier({
    fetch: async (input) => {
      calls.push(String(input))
      return Response.json({ dashboardUrl: TARGET.stackOrigin, oidc: { issuer: 'https://other.example.com/' } })
    },
  })
  await assert.rejects(() => verifier.verify(TARGET, [THEME.widget.logo_url]), /identifies OIDC issuer/)
  assert.deepEqual(calls, ['https://api.dev.example.com/api/config'])
})

test('the HTTP verifier rejects an HTML SPA fallback and oversized assets', async () => {
  const config = Response.json({ dashboardUrl: TARGET.stackOrigin, oidc: { issuer: TARGET.publicOidcIssuer } })
  let call = 0
  const htmlVerifier = new HttpBrandingVerifier({
    fetch: async () =>
      call++ === 0
        ? config
        : new Response('<html>', { headers: { 'access-control-allow-origin': '*', 'content-type': 'text/html' } }),
  })
  await assert.rejects(() => htmlVerifier.verify(TARGET, [THEME.widget.logo_url]), /Content-Type 'text\/html'/)

  call = 0
  const oversizedVerifier = new HttpBrandingVerifier({
    maxAssetBytes: 4,
    fetch: async () =>
      call++ === 0
        ? Response.json({ dashboardUrl: TARGET.stackOrigin, oidc: { issuer: TARGET.publicOidcIssuer } })
        : new Response('12345', {
            headers: { 'access-control-allow-origin': '*', 'content-type': 'image/png' },
          }),
  })
  await assert.rejects(() => oversizedVerifier.verify(TARGET, [THEME.widget.logo_url]), /4-byte download limit/)
})

test('the CLI requires an explicit action and stage', () => {
  assert.deepEqual(parseUniversalLoginArgs(['--help']), { action: 'help', stage: '', yes: false })
  assert.deepEqual(parseUniversalLoginArgs(['preview', '--stage', 'dev']), {
    action: 'preview',
    stage: 'dev',
    yes: false,
  })
  assert.throws(() => parseUniversalLoginArgs(['preview']), /--stage is required/)
  assert.throws(() => parseUniversalLoginArgs(['--stage', 'dev']), /action must be preview or apply/)
  assert.throws(() => parseUniversalLoginArgs(['destroy', '--stage', 'dev']), /action must be preview or apply/)
})

test('SIGINT aborts an interactive apply confirmation', async () => {
  const { branding } = service()
  const input = new PassThrough()
  const output = new PassThrough()
  const controller = new AbortController()
  output.on('data', (chunk) => {
    if (!chunk.toString().includes('Type "dev"')) return
    controller.abort(new Error('operator interrupted'))
    setImmediate(() => input.write('wrong-stage\n'))
  })

  await assert.rejects(
    () =>
      runUniversalLoginCommand(
        ['apply', '--stage', 'dev'],
        { branding, input, output, isTty: true },
        controller.signal,
      ),
    (error: unknown) => error instanceof Error && error.name === 'AbortError',
  )
})

test('the Auth0 adapter pins every call to the catalog tenant without interactivity', async () => {
  const calls: string[][] = []
  const cli = new Auth0ManagementCli({
    execute: async (args) => {
      calls.push(args)
      if (args[1] === 'get') return args[2] === 'branding/themes/default' ? { themeId: 'thm_1' } : {}
      return {}
    },
  })

  await cli.getDefaultTheme(TARGET)
  await cli.getTenantSettings(TARGET)
  await cli.getPromptText(TARGET, 'login', 'en')
  await cli.updateTheme(TARGET, 'thm_1', THEME)
  await cli.updateTenantSettings(TARGET, TENANT)
  await cli.putPromptText(TARGET, 'login', 'en', PROMPTS[0].text)

  assert.deepEqual(
    calls.map((args) => args.slice(0, 3).join(' ')),
    [
      'api get branding/themes/default',
      'api get tenants/settings',
      'api get prompts/login/custom-text/en',
      'api patch branding/themes/thm_1',
      'api patch tenants/settings',
      'api put prompts/login/custom-text/en',
    ],
  )
  assert.equal(calls.length, 6)
  for (const args of calls) {
    assert.deepEqual(args.slice(-4), ['--tenant', TARGET.auth0TenantDomain, '--no-input', '--no-color'])
  }
  assert.equal(
    calls.some((args) => args.slice(0, 2).join(' ') === 'tenants use'),
    false,
  )
})

test('the Auth0 adapter treats only an explicit 404 as an absent resource', async () => {
  const missing = new Auth0ManagementCli({
    execute: async () => {
      throw Object.assign(new Error('missing'), { stderr: 'Request failed with status code 404' })
    },
  })
  assert.equal(await missing.getDefaultTheme(TARGET), null)
  assert.deepEqual(await missing.getPromptText(TARGET, 'login', 'en'), {})

  const unauthorized = new Auth0ManagementCli({
    execute: async () => {
      throw Object.assign(new Error('unauthorized'), { stderr: 'Request failed with status code 401' })
    },
  })
  await assert.rejects(() => unauthorized.getDefaultTheme(TARGET), /unauthorized/)
})

test('the Auth0 adapter closes the CLI stdin, so a write never waits on it', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'boxlite-auth0-stdin-'))
  const previousPath = process.env.PATH
  // `auth0 api` reads a piped request body from stdin before it sends; this
  // stand-in drains stdin the same way, so it answers only once stdin ends.
  writeFileSync(join(directory, 'auth0'), "#!/bin/sh\ncat >/dev/null\nprintf '{}'\n")
  chmodSync(join(directory, 'auth0'), 0o755)
  process.env.PATH = `${directory}${delimiter}${previousPath ?? ''}`

  try {
    await new Auth0ManagementCli().putPromptText(TARGET, 'login', 'en', PROMPTS[0].text, AbortSignal.timeout(5_000))
  } finally {
    if (previousPath === undefined) delete process.env.PATH
    else process.env.PATH = previousPath
    rmSync(directory, { recursive: true, force: true })
  }
})

test('provisioning preserves unmanaged screens and fields when Auth0 replaces the prompt', async () => {
  const { branding, gateway } = service()
  gateway.prompts.set('login/en', {
    login: { title: 'Earlier', invitationTitle: 'Join this team' },
    other: { greeting: 'Hello' },
  })
  await branding.apply(await branding.prepare('dev'))
  assert.deepEqual(gateway.prompts.get('login/en'), {
    login: { title: 'Welcome back', invitationTitle: 'Join this team' },
    other: { greeting: 'Hello' },
  })
  assert.deepEqual((await branding.prepare('dev')).changes, [])
})

test('the provisioning command leaves enrolled themes and prompts to the protected workflow', async () => {
  const { branding, gateway } = service()
  gateway.theme = { ...gateway.theme, displayName: 'boxlite-console' }
  const prepared = await branding.prepare('dev')
  assert.match(renderPreview(prepared), /workflow manages the theme and prompts/)
  assert.deepEqual(
    prepared.changes.map((item) => item.kind),
    ['tenant'],
  )
  await branding.apply(prepared)
  assert.deepEqual(
    gateway.events.filter((entry) => entry.startsWith('write:')),
    ['write:tenant'],
  )
})

for (const name of ['logo.png', 'logo-00000000.png?v=2', 'logo-d59386e0.png#any']) {
  test('the verifier refuses assets without a verifiable version at ' + name, async () => {
    const verifier = new HttpBrandingVerifier({
      fetch: async (input) =>
        String(input).endsWith('/api/config')
          ? Response.json({ dashboardUrl: TARGET.stackOrigin, oidc: { issuer: TARGET.publicOidcIssuer } })
          : new Response('asset', { headers: { 'access-control-allow-origin': '*', 'content-type': 'image/png' } }),
    })
    await assert.rejects(verifier.verify(TARGET, [TARGET.stackOrigin + '/auth0/' + name]), /versioned asset/)
  })
}
