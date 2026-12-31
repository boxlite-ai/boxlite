import { cancellationScenario, subscriptionCancellationHandlers } from './subscription-cancellation-handlers'
/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { agentHandlers } from './agent-handlers'
import { auditHandlers } from './audit-handlers'
import { secretHandlers } from './secret-handlers'
import { apiKeyHandlers } from './api-key-handlers'
import { onboardingHandlers } from './onboarding-handlers'
import { domainHandlers } from './domain-handlers'
import { checkpointHandlers, createMockCheckpointBox } from './checkpoint-handlers'
import { sshHandlers } from './ssh-handlers'
import { tunnelHandlers } from './tunnel-handlers'
import { ciHandlers } from './ci-handlers'
import { resourceStateHandlers } from './resource-state-handlers'
import { cloudAppHandlers } from './cloud-app-handlers'
import { usageHandlers } from './usage-handlers'
import type { BoxSecretBinding, SecretMetadata } from '@/api/secret-types'
import {
  OrganizationEmail,
  OrganizationPlan,
  OrganizationWallet,
  PaginatedPaymentMethods,
  PaginatedWalletTransactions,
  PaymentMethod,
  UsageFundingBucket,
  UsagePrices,
  WalletCreditDetail,
  WalletTransaction,
} from '@/billing-api'
import { Invoice, PaginatedInvoices } from '@/billing-api/types/Invoice'
import { PaymentUrl } from '@/billing-api/types/OrganizationWallet'
import { Plan } from '@/billing-api/types/Plan'
import { isLegacyStarter } from '@/components/billing/planBenefits'
import {
  type Box,
  BoxProgressPhase,
  BoxState,
  NetworkMode,
  RegistryCredentialKind,
  type UsageConcurrencySeriesDto,
} from '@boxlite-ai/api-client'
import { catalogNameOf } from '@/lib/image-ref'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { http, HttpResponse } from 'msw'
import {
  MOCK_BOXES,
  MOCK_IMAGE_DETAILS,
  MOCK_IMAGE_LIMIT,
  MOCK_ORGANIZATION,
  MOCK_ORGANIZATION_MEMBER,
  MOCK_USER,
  MOCK_PAGINATED_BOXES,
  MOCK_REGISTRY_CREDENTIALS,
  buildBox,
  registerImageFromBox,
  MOCK_VOLUMES,
  MOCK_VOLUME_USAGE,
  buildInvoiceHistory,
  buildMockConfig,
  buildWalletHistory,
  newestFirst,
} from './fixtures'

const BILLING_API_URL = `${window.location.origin}/api/billing`
const API_URL = import.meta.env.VITE_API_URL
const MOCK_LOGS_ANCHOR_MS = Date.now()
// Keep startup arguments on detail reads, outside the shared list fixtures.
const startupByBox = new Map<string, Pick<Box, 'entrypoint' | 'cmd' | 'exitCode'>>([
  ['mock-box-running', { entrypoint: ['python'], cmd: ['server.py', '--port', '3000'] }],
  ['mock-box-stopped', { entrypoint: [], cmd: [], exitCode: 0 }],
])
const secretsByOrg = new Map<string, SecretMetadata[]>()
const bindingsByBox = new Map<string, BoxSecretBinding[]>([
  ['mock-box-running', [{ name: 'openai', hosts: ['api.openai.com'], headerNames: ['Authorization'] }]],
  ['mock-box-stopped', [{ name: 'github', hosts: ['api.github.com'], headerNames: ['Authorization'] }]],
])
// Keep the selected billing fixture through client-side navigation and refreshes in this tab;
// open a URL with another `?preview=` value to switch fixtures.
const previewKey = 'boxlite:mock-billing-preview'
const billingPreview = (() => {
  const requested = new URLSearchParams(window.location.search).get('preview')
  try {
    if (requested) sessionStorage.setItem(previewKey, requested)
    return requested ?? sessionStorage.getItem(previewKey)
  } catch {
    return requested
  }
})()
const newUserPreview = billingPreview === 'new-user' || billingPreview === 'new-user-unfunded'
const starterPreview =
  !billingPreview || billingPreview === 'subscription-cards' || billingPreview === 'trial-eligible' || newUserPreview
const mockOrganizations =
  import.meta.env.VITE_MOCK_MULTIPLE_ORGANIZATIONS === 'true'
    ? [
        { ...MOCK_ORGANIZATION, name: "Jordan's Project" },
        { ...MOCK_ORGANIZATION, id: 'demo-acme', name: 'Acme AI', isDefaultForAuthenticatedUser: false },
        {
          ...MOCK_ORGANIZATION,
          id: 'demo-research',
          name: 'Research Collective',
          isDefaultForAuthenticatedUser: false,
          appHostingPermissions: [],
        },
      ]
    : [MOCK_ORGANIZATION]

// Saved cards answer set-default and remove like the billing API: removing the
// default card promotes the next saved card.
const MOCK_PAYMENT_METHODS: PaymentMethod[] = [
  {
    id: '0f04d55c-7d77-4a19-af78-f4a18b2d5f91',
    isDefault: true,
    paymentProviderType: 'stripe',
    providerMethodId: 'pm_mock_visa',
    details: { brand: 'visa', last4: '4242', expMonth: 8, expYear: 2027 },
  },
  {
    id: 'bce26ca7-771d-47c4-898c-b73c93fd52a7',
    isDefault: false,
    paymentProviderType: 'stripe',
    providerMethodId: 'pm_mock_mastercard',
    details: { brand: 'mastercard', last4: '4444', expMonth: 12, expYear: 2029 },
  },
]

// Quickstart's agent handoff waits for a box created after it handed the key
// over, then for that box enabling inbound access. Static fixtures can reach neither
// stage, so both are exposed behind a switch that is off by default:
//   localStorage['qs-publish-demo'] = 'created' | 'published'
function quickstartHandoffDemoBox() {
  const stage = globalThis.localStorage?.getItem('qs-publish-demo')
  if (stage !== 'created' && stage !== 'published') return null
  return buildBox({
    id: 'mock-box-agent',
    name: 'agile-otter',
    state: BoxState.STARTED,
    createdAt: new Date().toISOString(),
    network: {
      outbound: { mode: NetworkMode.ENABLED, allow_net: [] },
      inbound: { mode: stage === 'published' ? NetworkMode.ENABLED : NetworkMode.DISABLED, allow_net: [] },
    },
  })
}

/** Boxes that block an image's removal: every one not destroyed, as the API counts them. */
function boxesReferencing(imageName: string) {
  return MOCK_BOXES.filter(
    (box) => box.desiredState !== 'destroyed' && box.image != null && catalogNameOf(box.image) === imageName,
  )
}

/** Boxes whose image a credential covers, which block the credential's removal. */
function boxesPullingThrough(credential: { registryHost: string; repositoryPrefix: string }) {
  return MOCK_BOXES.filter((box) => {
    if (box.desiredState === 'destroyed' || !box.image) return false
    const name = catalogNameOf(box.image)
    const [host, ...rest] = name.split('/')
    return host === credential.registryHost && `${rest.join('/')}/`.startsWith(credential.repositoryPrefix)
  })
}

function planCatalogHandlers(catalog: () => Plan[]) {
  return [
    http.get(`${BILLING_API_URL}/plan`, () => HttpResponse.json(catalog())),
    http.get(`${BILLING_API_URL}/organization/:organizationId/plan/trial-eligibility`, () => {
      // `new-user` previews a trial-eligible signup with no card; `new-user-unfunded` has no trial.
      const hasTrial =
        billingPreview === 'new-user' ||
        (billingPreview === 'trial-eligible' && MOCK_PAYMENT_METHODS.some((method) => method.isDefault))
      const plans = catalog().map((plan) => {
        const eligible = hasTrial && plan.selfServe && !isLegacyStarter(plan) && (plan.priceMonthlyCents ?? 0) > 0
        return { name: plan.name, eligible, durationSeconds: eligible ? 259200 : 0 }
      })
      return HttpResponse.json({ plans }, { headers: { 'Cache-Control': 'private, no-store' } })
    }),
  ]
}

export const handlers = [
  ...secretHandlers(secretsByOrg),
  ...agentHandlers,
  ...subscriptionCancellationHandlers(API_URL, BILLING_API_URL),
  ...auditHandlers(API_URL),
  ...resourceStateHandlers(API_URL),
  ...ciHandlers(newUserPreview),
  ...cloudAppHandlers(),
  ...usageHandlers(API_URL),
  ...sshHandlers,
  ...tunnelHandlers,
  ...domainHandlers(),
  ...checkpointHandlers,
  ...onboardingHandlers(API_URL),
  // Core dashboard surface — fully self-contained so `start:mock` needs no
  // backend and no login (see MockAuthProvider for the fake session).
  http.get(`${API_URL}/config`, () => HttpResponse.json(buildMockConfig(BILLING_API_URL))),
  http.get(`${API_URL}/users/me`, () =>
    HttpResponse.json({
      id: MOCK_USER.sub,
      name: MOCK_USER.name,
      email: MOCK_USER.email,
      publicKeys: [],
      createdAt: new Date(0).toISOString(),
    }),
  ),
  http.get(`${API_URL}/organizations`, () => HttpResponse.json(mockOrganizations)),
  http.get(`${API_URL}/organizations/:organizationId/referrals/count`, ({ params }) =>
    HttpResponse.json({ count: params.organizationId === MOCK_ORGANIZATION.id ? 12 : 0 }),
  ),
  http.get(`${API_URL}/organizations/:organizationId`, ({ params }) => {
    const organization = mockOrganizations.find(({ id }) => id === params.organizationId)
    return organization ? HttpResponse.json(organization) : new HttpResponse(null, { status: 404 })
  }),
  http.get(`${API_URL}/organizations/:organizationId/concurrency`, ({ request }) => {
    const url = new URL(request.url)
    const to = new Date(url.searchParams.get('to') ?? Date.now())
    const from = new Date(url.searchParams.get('from') ?? to.getTime() - 30 * 86_400_000)
    const dayMs = 86_400_000
    const pointCount = Math.max(2, Math.floor((to.getTime() - from.getTime()) / dayMs) + 1)
    const points = Array.from({ length: pointCount }, (_, index) => {
      const progress = index / (pointCount - 1)
      const wave = Math.sin(progress * Math.PI * 2) * 18
      const capacityRun = Math.max(0, 1 - Math.abs(progress - 0.78) / 0.12) * 55
      return {
        observedAt: new Date(from.getTime() + index * dayMs),
        runningBoxes: Math.max(0, Math.round(48 + wave + capacityRun)),
      }
    })
    points[points.length - 1] = { observedAt: to, runningBoxes: 62 }

    return HttpResponse.json<UsageConcurrencySeriesDto>({
      from,
      to,
      granularity: 'day',
      current: points.at(-1)?.runningBoxes ?? 0,
      points,
    })
  }),
  http.get(`${API_URL}/organizations/:organizationId/users`, () =>
    HttpResponse.json(
      globalThis.localStorage?.getItem('desktop-review-empty-members') === '1' ? [] : [MOCK_ORGANIZATION_MEMBER],
    ),
  ),
  // Latest-main Members also loads outgoing invitations; keep desktop preview offline.
  http.get(`${API_URL}/organizations/:organizationId/invitations`, () => HttpResponse.json([])),
  http.get(`${API_URL}/box/:boxId/secret-bindings`, ({ params, request }) => {
    const headers = { 'Cache-Control': 'private, no-store' }
    const org = request.headers.get('X-BoxLite-Organization-ID')
    const box = MOCK_BOXES.find((item) => item.id === params.boxId) ?? quickstartHandoffDemoBox()
    if (!box || box.id !== params.boxId || box.organizationId !== org)
      return new HttpResponse(null, { status: 404, headers })
    return HttpResponse.json(bindingsByBox.get(box.id) ?? [], { headers })
  }),
  http.get(`${API_URL}/box/:boxId/metrics/history`, ({ request }) => {
    const params = new URL(request.url).searchParams
    const start = Number(params.get('from'))
    const end = Number(params.get('to'))
    if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start) return HttpResponse.json([], { status: 400 })
    const cpu = [22, 30, 27, 31, 63, 35, 33, 29, 38, 74, 51, 53, 36, 26, 27, 46, 37, 87, 54, 58, 33, 32, 34]
    const mem = [28, 31, 33, 44, 45, 42, 47, 48, 50, 51, 56, 54, 58, 59, 60, 63, 57, 56, 55, 58, 54, 53, 56]
    const gib = 1024 ** 3
    const memTotal = 4 * gib
    const diskTotal = 20 * gib
    return HttpResponse.json(
      cpu.map((v, i) => ({
        timestamp_ms: Math.round(start + (i * (end - start)) / (cpu.length - 1)),
        cpu_percent: v,
        peak_cpu_percent: Math.min(100, v + 12),
        memory_bytes: Math.round((mem[i] / 100) * memTotal),
        peak_memory_bytes: Math.min(memTotal, Math.round(((mem[i] + 4) / 100) * memTotal)),
        memory_total_bytes: memTotal,
        disk_used_bytes: Math.round((4.2 + i * 0.04) * gib),
        disk_total_bytes: diskTotal,
        rx_bytes_per_second: 120_000 + (i % 5) * 45_000,
        tx_bytes_per_second: 65_000 + (i % 4) * 30_000,
      })),
    )
  }),
  http.get(`${API_URL}/box/:boxId/logs`, ({ params, request }) => {
    const searchParams = new URL(request.url).searchParams
    const boxId = String(params.boxId)
    const sourceFilter = searchParams.get('source')
    const streamFilter = searchParams.get('stream')
    const execFilter = searchParams.get('executionId')
    const fromRaw = searchParams.get('from')
    const toRaw = searchParams.get('to')
    const fromMs = fromRaw ? Number(fromRaw) : NaN
    const toMs = toRaw ? Number(toRaw) : NaN
    const ts = (offsetSec: number) => new Date(MOCK_LOGS_ANCHOR_MS - offsetSec * 1000).toISOString()

    const matches = (r: { timestamp: string; source: string; stream: string; executionId: string }) => {
      const t = Date.parse(r.timestamp)
      if (Number.isFinite(fromMs) && t < fromMs) return false
      if (Number.isFinite(toMs) && t > toMs) return false
      if (sourceFilter && r.source !== sourceFilter) return false
      if (streamFilter && r.stream !== streamFilter) return false
      if (execFilter && r.executionId !== execFilter) return false
      return true
    }

    // Empty state demo on creating/pulling box
    if (boxId === 'mock-box-pulling') {
      return HttpResponse.json({ items: [], hasMore: false })
    }

    // Stopped box: historical batch worker logs
    if (boxId === 'mock-box-stopped' || boxId === 'mock-box-agent-2') {
      const items = [
        {
          timestamp: ts(7200),
          source: 'main',
          stream: 'stdout',
          executionId: '',
          body: 'Starting batch-worker v1.8.0 (python 3.12.7)',
        },
        {
          timestamp: ts(7195),
          source: 'exec',
          stream: 'stdout',
          executionId: 'exec_01k8j2a9f',
          body: '$ python3 -m jobs.export_parquet --date 2026-12-28',
        },
        {
          timestamp: ts(7180),
          source: 'exec',
          stream: 'stdout',
          executionId: 'exec_01k8j2a9f',
          body: 'Read 142,880 rows from /data/events.parquet in 1.84s',
        },
        {
          timestamp: ts(7174),
          source: 'exec',
          stream: 'stderr',
          executionId: 'exec_01k8j2a9f',
          body: 'DeprecationWarning: pyarrow.parquet.write_metadata will change in v18',
        },
        {
          timestamp: ts(7160),
          source: 'exec',
          stream: 'stdout',
          executionId: 'exec_01k8j2a9f',
          body: 'Uploaded artifact s3://exports/2026-12-28.parquet (38.4 MiB) exit=0',
        },
        {
          timestamp: ts(7155),
          source: 'main',
          stream: 'stdout',
          executionId: '',
          body: 'Received SIGTERM; draining worker and shutting down cleanly',
        },
      ].filter(matches)
      return HttpResponse.json({ items, hasMore: false })
    }

    // Error box: crash stacktrace logs
    if (boxId === 'mock-box-error') {
      const items = [
        {
          timestamp: ts(900),
          source: 'main',
          stream: 'stdout',
          executionId: '',
          body: 'node dist/server.js --port 8080',
        },
        {
          timestamp: ts(898),
          source: 'main',
          stream: 'stdout',
          executionId: '',
          body: 'Connecting to upstream redis://cache.internal:6379',
        },
        {
          timestamp: ts(895),
          source: 'main',
          stream: 'stderr',
          executionId: '',
          body: 'Error: ECONNREFUSED 10.0.4.18:6379 (attempt 1/3)',
        },
        {
          timestamp: ts(892),
          source: 'main',
          stream: 'stderr',
          executionId: '',
          body: 'Error: ECONNREFUSED 10.0.4.18:6379 (attempt 2/3)',
        },
        {
          timestamp: ts(889),
          source: 'main',
          stream: 'stderr',
          executionId: '',
          body: 'FATAL: Redis unreachable after 3 retries — exiting with code 1',
        },
        {
          timestamp: ts(889),
          source: 'main',
          stream: 'stderr',
          executionId: '',
          body: '    at connectRedis (/app/dist/cache.js:44:15)',
        },
      ].filter(matches)
      return HttpResponse.json({ items, hasMore: false })
    }

    const base = [
      {
        timestamp: ts(420),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'Bootstrapping container entrypoint /usr/local/bin/web-api',
      },
      {
        timestamp: ts(418),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'Applying schema checks (0 pending migrations)',
      },
      {
        timestamp: ts(415),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'Warmup probe /readyz -> 200 OK (18ms)',
      },
      {
        timestamp: ts(210),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'Starting web-api v2.4.1 (node 22.12.0, pid=1)',
      },
      {
        timestamp: ts(209),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'Loaded configuration from /etc/web-api/config.yaml (concurrency=8)',
      },
      {
        timestamp: ts(208),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'Listening on http://0.0.0.0:3000',
      },
      {
        timestamp: ts(185),
        source: 'exec',
        stream: 'stdout',
        executionId: 'exec_01k8m9f2a',
        body: '$ python3 scripts/seed_index.py --batch 500',
      },
      {
        timestamp: ts(184),
        source: 'exec',
        stream: 'stdout',
        executionId: 'exec_01k8m9f2a',
        body: 'Connected to local SQLite store at /workspace/data/index.db',
      },
      {
        timestamp: ts(183),
        source: 'exec',
        stream: 'stderr',
        executionId: 'exec_01k8m9f2a',
        body: 'WARNING: missing optional field "embedding_v2" in 3 rows, falling back to v1',
      },
      {
        timestamp: ts(181),
        source: 'exec',
        stream: 'stdout',
        executionId: 'exec_01k8m9f2a',
        body: 'Indexed 500 documents in 1.11s (exit 0)',
      },
      {
        timestamp: ts(120),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'POST /v1/jobs 202 Accepted job_id=job_94ac12 latency_ms=14',
      },
      {
        timestamp: ts(118),
        source: 'main',
        stream: 'stderr',
        executionId: '',
        body: 'Error: upstream webhook timeout after 1500ms (url=https://hooks.internal/notify, attempt=1/3)',
      },
      {
        timestamp: ts(116),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'Retrying webhook delivery job_id=job_94ac12 attempt=2/3 -> 200 OK',
      },
      {
        timestamp: ts(75),
        source: 'exec',
        stream: 'stdout',
        executionId: 'exec_01k8ma4c7',
        body: '$ pytest tests/test_pipeline.py -q',
      },
      {
        timestamp: ts(73),
        source: 'exec',
        stream: 'stderr',
        executionId: 'exec_01k8ma4c7',
        body: 'FAILED tests/test_pipeline.py::test_parse_empty_payload - AssertionError: expected 400, got 500',
      },
      {
        timestamp: ts(73),
        source: 'exec',
        stream: 'stderr',
        executionId: 'exec_01k8ma4c7',
        body: '  File "/workspace/src/parser.py", line 84, in parse_payload: KeyError: "records"',
      },
      {
        timestamp: ts(72),
        source: 'exec',
        stream: 'stdout',
        executionId: 'exec_01k8ma4c7',
        body: '1 failed, 18 passed in 1.49s',
      },
      {
        timestamp: ts(30),
        source: 'main',
        stream: 'stderr',
        executionId: '',
        body: '[boxlite] logs rate-limited, some output dropped',
      },
      {
        timestamp: ts(12),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'GET /healthz 200 OK rss=148MiB open_fds=42',
      },
      {
        timestamp: ts(3),
        source: 'main',
        stream: 'stdout',
        executionId: '',
        body: 'POST /v1/jobs 202 Accepted job_id=job_94ac19 payload={"items":[1,2,3],"mode":"batch"} latency_ms=9',
      },
    ].filter(matches)

    return HttpResponse.json({ items: base, hasMore: false })
  }),
  http.get(`${API_URL}/box/paginated`, ({ request }) => {
    const searchParams = new URL(request.url).searchParams
    const states = [...searchParams.getAll('states'), ...searchParams.getAll('states[]')].flatMap((s) => s.split(','))
    const prefix = searchParams.get('name')?.toLowerCase()
    // A brand-new account has no boxes, which static fixtures cannot show;
    // `localStorage['qs-empty-demo'] = '1'` empties the list for that screen.
    if (
      globalThis.localStorage?.getItem('qs-empty-demo') === '1' ||
      globalThis.localStorage?.getItem('desktop-review-empty') === '1'
    ) {
      return HttpResponse.json({ ...MOCK_PAGINATED_BOXES, items: [], total: 0 })
    }
    const agentBox = quickstartHandoffDemoBox()
    const boxes = agentBox ? [agentBox, ...MOCK_BOXES] : MOCK_BOXES
    const items = boxes.filter(
      (box) =>
        (!prefix || box.name?.toLowerCase().startsWith(prefix) || box.id === prefix) &&
        (!states.length || (box.state != null && states.includes(box.state))),
    )
    const field = searchParams.get('sort')
    const order = searchParams.get('order') === 'asc' ? 1 : -1
    if (field === 'name' || field === 'state' || field === 'updatedAt') {
      items.sort((a, b) => order * (a[field] ?? '').localeCompare(b[field] ?? ''))
    }
    const page = Math.max(1, Number(searchParams.get('page')) || 1)
    const limit = Math.max(1, Number(searchParams.get('limit')) || DEFAULT_PAGE_SIZE)
    const total = items.length
    const totalPages = Math.ceil(total / limit)
    return HttpResponse.json({ page, total, totalPages, items: items.slice((page - 1) * limit, page * limit) })
  }),
  // The Box API's create, which the New Box dialog calls on the page's own
  // origin. The box pulls for a moment, then starts; reaching STARTED is what
  // puts its image in the catalog, as the API's registrar does.
  http.post('*/v1/:organizationId/boxes', async ({ params, request }) => {
    const body = (await request.json()) as {
      checkpoint_id?: string
      name?: string
      image?: string
      cpus?: number
      memory_mib?: number
      entrypoint?: string[]
      cmd?: string[]
      secrets?: { secret: string }[]
    }
    if (body.checkpoint_id !== undefined) {
      if (!body.checkpoint_id || Object.keys(body).some((key) => key !== 'checkpoint_id' && key !== 'name'))
        return HttpResponse.json({ message: 'Expected a checkpoint selector and optional name' }, { status: 400 })
      return createMockCheckpointBox(String(params.organizationId), body.checkpoint_id, body.name)
    }
    const organizationId = String(params.organizationId)
    const bindings: BoxSecretBinding[] = []
    for (const { secret } of body.secrets ?? []) {
      const record = secretsByOrg.get(organizationId)?.find(({ name }) => name === secret)
      if (!record) return HttpResponse.json({ message: 'Secret not found' }, { status: 404 })
      bindings.push({ name: record.name, hosts: record.hosts, headerNames: Object.keys(record.headers) })
    }
    const image = body.image || 'ghcr.io/boxlite-ai/boxlite-agent-base:mock'
    const id = `mock-box-${Math.abs(Date.now() % 100000000)}`
    const box = buildBox({
      id,
      organizationId,
      name: body.name || `box-${id.slice(-5)}`,
      state: BoxState.CREATING,
      image,
      cpu: body.cpus ?? 1,
      memory: body.memory_mib ? body.memory_mib / 1024 : 1,
      progress: { phase: BoxProgressPhase.PREPARING_IMAGE, retryAfterMs: 5000 },
    })
    startupByBox.set(id, { entrypoint: body.entrypoint ?? [], cmd: body.cmd ?? [] })
    bindingsByBox.set(id, bindings)
    MOCK_BOXES.unshift(box)
    MOCK_PAGINATED_BOXES.items = MOCK_BOXES
    MOCK_PAGINATED_BOXES.total = MOCK_BOXES.length
    setTimeout(() => {
      box.state = BoxState.STARTED
      box.progress = undefined
      registerImageFromBox(image)
    }, 4000)
    return HttpResponse.json(
      {
        box_id: id,
        name: box.name,
        status: 'creating',
        created_at: box.createdAt,
        updated_at: box.updatedAt,
        image,
        cpus: box.cpu,
        memory_mib: (box.memory ?? 1) * 1024,
        labels: {},
        auto_stop: 0,
        auto_delete: 0,
      },
      { status: 201 },
    )
  }),
  http.post('*/v1/:organizationId/boxes/:boxId/start', () => new HttpResponse(null, { status: 204 })),
  http.get(`${API_URL}/box/:boxIdOrName`, ({ params }) => {
    const demo = quickstartHandoffDemoBox()
    const box =
      (demo && demo.id === params.boxIdOrName ? demo : undefined) ??
      MOCK_BOXES.find((b) => b.id === params.boxIdOrName) ??
      MOCK_BOXES[0]
    if (!box) return new HttpResponse(null, { status: 404 })
    return HttpResponse.json({ ...box, ...(startupByBox.get(box.id) ?? { entrypoint: [], cmd: [] }) })
  }),

  // Network / preview surface. `network.inbound` is mutated in place so the
  // detail page reflects the toggle after its query is invalidated, the way it
  // does against a real API.
  http.put(`${API_URL}/v1/:prefix/boxes/:boxId/network/inbound`, async ({ params, request }) => {
    const box = MOCK_BOXES.find((b) => b.id === params.boxId)
    if (!box?.network) return new HttpResponse(null, { status: 404 })
    const { mode } = (await request.json()) as { mode: NetworkMode }
    box.network.inbound = { mode, allow_net: [] }
    return HttpResponse.json(box.network.inbound)
  }),
  // Volumes. Deletion mirrors the real service (volume.service.ts:74-113):
  // a volume still mounted by a live box is refused with 409, and a successful
  // delete only moves the row to `pending_delete` — the reconciler finishes it
  // later, so the row must not vanish from the list.
  http.get(`${API_URL}/volumes`, () =>
    HttpResponse.json(globalThis.localStorage?.getItem('desktop-review-empty') === '1' ? [] : MOCK_VOLUMES),
  ),
  http.post(`${API_URL}/volumes`, async ({ request }) => {
    const body = (await request.json()) as {
      name?: string
      storageBackend?: 'standard' | 'performance'
    }
    const created = {
      id: `vol-${Math.abs(Date.now() % 100000000)}`,
      name: body?.name || 'unnamed-volume',
      organizationId: MOCK_ORGANIZATION.id,
      storageBackend: body?.storageBackend || 'standard',
      instance: body?.storageBackend === 'performance' ? 'boxlite-dev-shared' : undefined,
      state: body?.storageBackend === 'performance' ? 'ready' : 'creating',
      createdAt: new Date().toISOString(),
      updatedAt: new Date().toISOString(),
    }
    MOCK_VOLUMES.unshift(created as (typeof MOCK_VOLUMES)[number])
    // Creation is asynchronous upstream; become mountable shortly after.
    setTimeout(() => {
      const row = MOCK_VOLUMES.find((v) => v.id === created.id)
      if (row) row.state = 'ready' as (typeof row)['state']
    }, 2500)
    return HttpResponse.json(created, { status: 201 })
  }),
  http.delete(`${API_URL}/volumes/:volumeId`, ({ params }) => {
    const id = String(params.volumeId)
    const inUse = MOCK_VOLUME_USAGE[id] ?? []
    if (inUse.length > 0) {
      return HttpResponse.json(
        {
          statusCode: 409,
          message: `Volume cannot be deleted because it is in use by one or more boxes (e.g. ${inUse[0].boxName})`,
          error: 'Conflict',
        },
        { status: 409 },
      )
    }
    const row = MOCK_VOLUMES.find((v) => v.id === id)
    if (!row) return new HttpResponse(null, { status: 404 })
    row.state = 'pending_delete' as (typeof row)['state']
    return new HttpResponse(null, { status: 204 })
  }),

  // Image catalog and registry logins. Static registry routes are declared
  // before `/images/:idOrRef`, as the real API orders them. Deleting a catalog
  // image is soft and answers 409 while a box can still boot from it; curated
  // images cannot be deleted at all.
  // `localStorage['registries-unsupported'] = '1'` answers as a deploy with
  // no secret store does (registries.service.ts), for that state of the panel.
  http.get(`${API_URL}/images/registries`, () =>
    globalThis.localStorage?.getItem('registries-unsupported') === '1'
      ? HttpResponse.json(
          {
            statusCode: 501,
            message: 'Registry credentials are not configured for this deployment',
            code: 'unsupported',
          },
          { status: 501 },
        )
      : HttpResponse.json(
          globalThis.localStorage?.getItem('desktop-review-empty') === '1' ? [] : MOCK_REGISTRY_CREDENTIALS,
        ),
  ),
  http.post(`${API_URL}/images/registries`, async ({ request }) => {
    const body = (await request.json()) as {
      registryHost: string
      repositoryPrefix?: string
      username: string
      password: string
    }
    const repositoryPrefix = body.repositoryPrefix ?? ''
    const taken = MOCK_REGISTRY_CREDENTIALS.some(
      (c) => c.registryHost === body.registryHost && c.repositoryPrefix === repositoryPrefix,
    )
    if (taken) {
      return HttpResponse.json(
        {
          statusCode: 409,
          message: `A credential for ${body.registryHost}/${repositoryPrefix} already exists; update it to replace the login`,
          error: 'Conflict',
        },
        { status: 409 },
      )
    }
    const created = {
      id: `reg-${Math.abs(Date.now() % 100000000)}`,
      kind: RegistryCredentialKind.BASIC,
      registryHost: body.registryHost,
      repositoryPrefix,
      username: body.username,
      createdBy: 'mock-user',
      createdAt: new Date().toISOString(),
    }
    MOCK_REGISTRY_CREDENTIALS.unshift(created)
    return HttpResponse.json(created, { status: 201 })
  }),
  http.put(`${API_URL}/images/registries/:id`, async ({ params, request }) => {
    const credential = MOCK_REGISTRY_CREDENTIALS.find((item) => item.id === params.id)
    if (!credential) return new HttpResponse(null, { status: 404 })
    const body = (await request.json()) as { username: string; password: string }
    if (!body.username || !body.password || Object.keys(body).some((key) => !['username', 'password'].includes(key))) {
      return HttpResponse.json(
        { message: 'A username and password are required; scope cannot change' },
        { status: 400 },
      )
    }
    credential.username = body.username
    return HttpResponse.json(credential)
  }),
  http.delete(`${API_URL}/images/registries/:id`, ({ params }) => {
    const index = MOCK_REGISTRY_CREDENTIALS.findIndex((c) => c.id === params.id)
    if (index < 0) return new HttpResponse(null, { status: 404 })
    const holders = boxesPullingThrough(MOCK_REGISTRY_CREDENTIALS[index])
    if (holders.length > 0) {
      return HttpResponse.json(
        {
          statusCode: 409,
          message: `Registry credential ${params.id} cannot be removed while ${holders.length} box(es) pull through it: ${holders.map((b) => b.id).join(', ')}`,
          error: 'Conflict',
        },
        { status: 409 },
      )
    }
    MOCK_REGISTRY_CREDENTIALS.splice(index, 1)
    return new HttpResponse(null, { status: 204 })
  }),
  http.get(`${API_URL}/images/usage`, () => {
    const owned = (globalThis.localStorage?.getItem('desktop-review-empty') === '1' ? [] : MOCK_IMAGE_DETAILS).filter(
      (i) => !i.curated,
    )
    return HttpResponse.json({
      count: owned.length,
      limit: MOCK_IMAGE_LIMIT,
      knownBytes: owned.reduce((sum, i) => sum + (i.sizeBytes ?? 0), 0),
    })
  }),
  http.get(`${API_URL}/images`, () =>
    HttpResponse.json(
      (globalThis.localStorage?.getItem('desktop-review-empty') === '1' ? [] : MOCK_IMAGE_DETAILS).map((detail) => {
        const image: Partial<typeof detail> = { ...detail }
        delete image.versions
        delete image.history
        return image
      }),
    ),
  ),
  http.get(`${API_URL}/images/:idOrRef`, ({ params }) => {
    const key = decodeURIComponent(String(params.idOrRef))
    const image = MOCK_IMAGE_DETAILS.find((i) => i.id === key || i.name === key)
    return image ? HttpResponse.json(image) : new HttpResponse(null, { status: 404 })
  }),
  http.delete(`${API_URL}/images/:idOrRef`, ({ params }) => {
    const key = decodeURIComponent(String(params.idOrRef))
    const index = MOCK_IMAGE_DETAILS.findIndex((i) => i.id === key || i.name === key)
    if (index < 0) return new HttpResponse(null, { status: 404 })
    const image = MOCK_IMAGE_DETAILS[index]
    if (image.curated) {
      return HttpResponse.json(
        { statusCode: 403, message: 'Curated images belong to the operator', error: 'Forbidden' },
        { status: 403 },
      )
    }
    const holders = boxesReferencing(image.name)
    if (holders.length > 0) {
      return HttpResponse.json(
        {
          statusCode: 409,
          message: `Image '${image.name}' cannot be removed while ${holders.length} box(es) can still boot from it: ${holders.map((b) => b.id).join(', ')}`,
          error: 'Conflict',
        },
        { status: 409 },
      )
    }
    MOCK_IMAGE_DETAILS.splice(index, 1)
    return new HttpResponse(null, { status: 204 })
  }),
  // Pinning answers as the API does: OCI tag syntax, a READY version of this
  // image, and 409 for any existing name, the same version included.
  http.post(`${API_URL}/images/:idOrRef/aliases`, async ({ params, request }) => {
    const key = decodeURIComponent(String(params.idOrRef))
    const image = MOCK_IMAGE_DETAILS.find((i) => i.id === key || i.name === key)
    if (!image) return new HttpResponse(null, { status: 404 })
    const body = (await request.json()) as { alias: string; versionId: string }
    if (image.curated) {
      return HttpResponse.json(
        {
          statusCode: 400,
          message: `Image '${image.name}' is provided by the operator, so its aliases cannot be changed`,
        },
        { status: 400 },
      )
    }
    if (!/^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$/.test(body.alias)) {
      return HttpResponse.json(
        { statusCode: 400, message: `Image alias '${body.alias}' must use OCI tag syntax` },
        { status: 400 },
      )
    }
    const version = image.versions.find((v) => v.id === body.versionId)
    if (!version) {
      return HttpResponse.json(
        { statusCode: 400, message: `Version '${body.versionId}' is not a version of image '${image.name}'` },
        { status: 400 },
      )
    }
    if (image.aliases.includes(body.alias)) {
      return HttpResponse.json(
        {
          statusCode: 409,
          message: `Alias '${body.alias}' already exists for image '${image.name}'; delete it explicitly before creating it again`,
          code: 'already_exists',
        },
        { status: 409 },
      )
    }
    image.aliases.push(body.alias)
    version.aliases.push(body.alias)
    image.history.unshift({
      aliasName: body.alias,
      fromVersionId: null,
      fromDigest: null,
      toVersionId: version.id,
      toDigest: version.digest,
      actorId: MOCK_ORGANIZATION_MEMBER.userId,
      createdAt: new Date().toISOString(),
    })
    return new HttpResponse(null, { status: 201 })
  }),
  // Unpinning writes no history event, as the API does not.
  http.delete(`${API_URL}/images/:idOrRef/aliases/:alias`, ({ params }) => {
    const key = decodeURIComponent(String(params.idOrRef))
    const alias = decodeURIComponent(String(params.alias))
    const image = MOCK_IMAGE_DETAILS.find((i) => i.id === key || i.name === key)
    if (!image) return new HttpResponse(null, { status: 404 })
    if (!image.aliases.includes(alias)) {
      return HttpResponse.json(
        { statusCode: 404, message: `Alias '${alias}' not found for image '${image.name}'` },
        { status: 404 },
      )
    }
    image.aliases = image.aliases.filter((a) => a !== alias)
    for (const version of image.versions) version.aliases = version.aliases.filter((a) => a !== alias)
    return new HttpResponse(null, { status: 204 })
  }),

  http.get(`${API_URL}/shared-regions`, () =>
    HttpResponse.json(
      new URLSearchParams(globalThis.location?.search).get('preview') === 'fleet'
        ? [{ id: 'mock', name: 'US West' }]
        : [],
    ),
  ),
  ...apiKeyHandlers,
  http.get(`${BILLING_API_URL}/organization/:organizationId/portal-url`, async () => {
    return HttpResponse.json<string>(`${BILLING_API_URL}/portal`)
  }),
  http.get(`${BILLING_API_URL}/usage-prices`, async () => {
    // The live dev response, verbatim — including the fractional cents that make
    // disk $0.00 under whole-cent formatting.
    return HttpResponse.json<UsagePrices>({
      schemaVersion: 1,
      currency: 'USD',
      prices: [
        { code: 'cpu', unit: 'core_hour', unitPriceCents: 5.04 },
        { code: 'gpu', unit: 'gpu_hour', unitPriceCents: 100 },
        { code: 'mem', unit: 'gib_hour', unitPriceCents: 1.44 },
        { code: 'disk', unit: 'gib_hour', unitPriceCents: 0.018 },
      ],
    })
  }),
  ...planCatalogHandlers(() => {
    const enterprise: Plan = {
      id: 'enterprise',
      name: 'Enterprise',
      priceMonthlyCents: null,
      includedQuotaCents: null,
      concurrencyLimit: null,
      selfServe: false,
    }
    // These previews, and the new-user ones, use the live tiers: Starter, Team and the retired Starter.
    if (starterPreview) {
      return [
        {
          id: 'starter',
          name: 'NoSubscription',
          priceMonthlyCents: 0,
          includedQuotaCents: 0,
          concurrencyLimit: 20,
          selfServe: true,
        },
        {
          id: 'pro',
          name: 'Starter',
          priceMonthlyCents: 1000,
          includedQuotaCents: 10000,
          concurrencyLimit: 80,
          selfServe: true,
        },
        {
          id: 'max',
          name: 'Team',
          priceMonthlyCents: 10000,
          includedQuotaCents: 100000,
          concurrencyLimit: 1000,
          selfServe: true,
        },
        {
          id: 'legacy',
          name: 'Starter (legacy)',
          priceMonthlyCents: 500,
          includedQuotaCents: 2000,
          concurrencyLimit: 40,
          selfServe: true,
        },
        ...(billingPreview === 'trial-eligible' ? [enterprise] : []),
      ]
    }
    // Mirrors the billing service's own standard-plan catalog (Subscription.md
    // v2 §3). Enterprise carries nulls — the contact-sales card, not missing
    // data — and is not self-serve.
    return [
      {
        id: 'starter',
        name: 'Starter',
        priceMonthlyCents: 1_900,
        includedQuotaCents: 3_000,
        concurrencyLimit: 20,
        selfServe: true,
      },
      {
        id: 'pro',
        name: 'Pro',
        priceMonthlyCents: 14_900,
        includedQuotaCents: 25_000,
        concurrencyLimit: 100,
        selfServe: true,
      },
      {
        id: 'max',
        name: 'Max',
        priceMonthlyCents: 49_900,
        includedQuotaCents: 90_000,
        concurrencyLimit: 1_000,
        selfServe: true,
      },
      enterprise,
    ]
  }),
  http.get(`${BILLING_API_URL}/organization/:organizationId/wallet`, async () => {
    const preview = billingPreview
    if (preview === 'balance-error') return new HttpResponse(null, { status: 503 })
    const empty = newUserPreview || preview === 'balance-empty'
    const walletOnly =
      preview === 'balance-wallet' ||
      preview === 'balance-wallet-fallback' ||
      preview === 'trial-eligible' ||
      (preview === 'subscription-cancel' && cancellationScenario === 'none')
    const grantedAt = Math.floor(Date.now() / 1000) - 7 * 86_400
    const credit = (
      type: WalletCreditDetail['type'],
      includeCreditCents: number,
      remainingCreditCents: number,
    ): WalletCreditDetail => ({
      type,
      includeCreditCents,
      remainingCreditCents,
      consumedCreditCents: includeCreditCents - remainingCreditCents,
      grantedAt,
      ...(type !== 'purchased' && { expiresAt: grantedAt + 30 * 86_400 }),
    })
    const creditDetails: WalletCreditDetail[] = []
    if (!empty && !walletOnly) {
      const included = starterPreview ? 10000 : 25000
      creditDetails.push(credit('planIncluded', included, included * 0.75))
      if (preview !== 'balance-subscription') {
        creditDetails.push(credit('granted', 3000, 2000), credit('granted', 5000, 4000))
      }
    }
    if (!empty && preview !== 'balance-subscription') {
      creditDetails.push(credit('purchased', 1000, 1000))
    }
    const balanceCents = creditDetails.reduce((sum, detail) => sum + detail.remainingCreditCents, 0)
    return HttpResponse.json<OrganizationWallet>({
      balanceCents,
      ongoingBalanceCents: preview === 'subscription-cards' ? balanceCents - 100 : balanceCents,
      creditDetails,
      name: 'Wallet',
      creditCardConnected: !newUserPreview,
      automaticTopUp: undefined,
      usageChargeMultiplier: '1.0000',
    })
  }),
  http.post(
    `${API_URL}/organizations/:organizationId/experimental-feature-requests`,
    () => new HttpResponse(null, { status: 204 }),
  ),
  http.post(`${API_URL}/organizations/:organizationId/coupon-claims`, async ({ request }) => {
    const { couponCode } = (await request.json()) as { couponCode: string }
    return couponCode === 'ACME50'
      ? HttpResponse.json({ status: 'pending', result: null }, { status: 202 })
      : HttpResponse.json({ code: 'coupon_not_found', message: 'Coupon not found.' }, { status: 404 })
  }),
  http.post(`${BILLING_API_URL}/organization/:organizationId/redeem-coupon/:code`, async ({ params }) =>
    params.code === 'ACME50'
      ? HttpResponse.json({ message: 'Coupon ACME50 redeemed: $50.00 added to your wallet' })
      : HttpResponse.json({ message: `Coupon ${params.code} not found` }, { status: 400 }),
  ),
  http.get(`${BILLING_API_URL}/organization/:organizationId/payment-methods`, async ({ request }) => {
    if (newUserPreview)
      return HttpResponse.json({ paymentMethods: [], meta: { currentPage: 1, totalPages: 0, totalCount: 0 } })
    const url = new URL(request.url)
    const page = parseInt(url.searchParams.get('page') || '1', 10)
    const perPage = Math.min(parseInt(url.searchParams.get('perPage') || '20', 10), 100)
    const paymentMethods = MOCK_PAYMENT_METHODS
    const totalCount = paymentMethods.length
    const totalPages = Math.ceil(totalCount / perPage)
    const start = (page - 1) * perPage

    return HttpResponse.json<PaginatedPaymentMethods>({
      paymentMethods: paymentMethods.slice(start, start + perPage),
      meta: {
        currentPage: page,
        totalPages,
        totalCount,
        nextPage: page < totalPages ? page + 1 : null,
        prevPage: page > 1 ? page - 1 : null,
      },
    })
  }),
  http.post(`${BILLING_API_URL}/organization/:organizationId/payment-methods/:cardId/default`, ({ params }) => {
    if (!MOCK_PAYMENT_METHODS.some((method) => method.id === params.cardId)) {
      return new HttpResponse(null, { status: 404 })
    }
    for (const method of MOCK_PAYMENT_METHODS) method.isDefault = method.id === params.cardId
    return new HttpResponse(null, { status: 204 })
  }),
  http.delete(`${BILLING_API_URL}/organization/:organizationId/payment-methods/:cardId`, ({ params }) => {
    const index = MOCK_PAYMENT_METHODS.findIndex((method) => method.id === params.cardId)
    if (index < 0) return new HttpResponse(null, { status: 404 })
    const [removed] = MOCK_PAYMENT_METHODS.splice(index, 1)
    if (removed.isDefault && MOCK_PAYMENT_METHODS.length > 0) MOCK_PAYMENT_METHODS[0].isDefault = true
    return new HttpResponse(null, { status: 204 })
  }),
  http.get(`${BILLING_API_URL}/organization/:organizationId/tags`, ({ params, request }) => {
    const { organizationId } = params
    const tag = new URL(request.url).searchParams.get('tag')
    if (tag !== 'ambassador' || (organizationId !== MOCK_ORGANIZATION.id && organizationId !== 'demo-acme')) {
      return new HttpResponse(null, { status: 404 })
    }
    const tagInfo = organizationId === MOCK_ORGANIZATION.id ? { ambassador: { name: 'Jordan Lee' } } : {}
    return HttpResponse.json({ organizationId, tag, tagInfo, visibleToUser: true })
  }),
  http.get(`${BILLING_API_URL}/organization/:organizationId/referral-code`, ({ params }) => {
    const index = mockOrganizations.findIndex(({ id }) => id === params.organizationId)
    const code = ['7KMNP4XZQ2', 'ABCD2345EF', 'GHJK6789LM'][index]
    if (!code) return new HttpResponse(null, { status: 404 })
    return HttpResponse.json({
      organizationId: params.organizationId,
      code,
      createdAt: '2026-12-08T03:15:42Z',
      reward: null,
    })
  }),
  http.get(`${BILLING_API_URL}/organization/:organizationId/plan`, async () => {
    const preview = billingPreview
    if (newUserPreview || preview === 'balance-wallet' || preview === 'trial-eligible') return HttpResponse.json({})
    const empty = preview === 'balance-empty' || preview === 'balance-wallet-fallback'
    const includedQuotaCents = starterPreview ? 10000 : 25000
    // Mirrors the billing service's own mock seed: pro, a quarter used,
    // pinned mid-cycle so the meter renders deterministically. The real
    // route wraps this in a `plan` key ({} means no live plan), never a
    // bare object or null.
    return HttpResponse.json<{ plan?: OrganizationPlan }>({
      plan: {
        planId: 'pro',
        planName: starterPreview ? 'Starter' : 'Pro',
        status: 'active',
        cycleFrom: new Date(Date.UTC(2026, 7, 5)),
        cycleTo: new Date(Date.UTC(2026, 8, 5)),
        includedQuotaCents,
        quotaConsumedCents: empty ? includedQuotaCents : includedQuotaCents / 4,
        quotaRemainingCents: empty ? 0 : includedQuotaCents * 0.75,
      },
    })
  }),
  http.post(`${BILLING_API_URL}/organization/:organizationId/plan/upgrade`, async () => {
    return new HttpResponse(null, { status: 204 })
  }),
  http.post(`${BILLING_API_URL}/organization/:organizationId/plan/downgrade`, async () => {
    return new HttpResponse(null, { status: 204 })
  }),
  http.delete(`${BILLING_API_URL}/organization/:organizationId/plan/pending`, async () => {
    return new HttpResponse(null, { status: 204 })
  }),
  // Vary the credit mix by interval so each source has a distinct trend.
  http.get(`${BILLING_API_URL}/organization/:organizationId/usage/series`, async ({ request }) => {
    const url = new URL(request.url)
    const granularity = url.searchParams.get('granularity') === 'hour' ? 'hour' : 'day'
    const stepMs = granularity === 'hour' ? 3_600_000 : 86_400_000
    const to = Date.parse(url.searchParams.get('to') ?? '') || Date.now()
    const from = Date.parse(url.searchParams.get('from') ?? '') || to - 30 * 86_400_000

    const buckets: UsageFundingBucket<string>[] = []
    for (let start = from; start + stepMs <= to; start += stepMs) {
      const index = Math.floor(start / stepMs)
      const totalCents = granularity === 'day' ? 420 + ((index * 37) % 350) : 30 + ((index * 13) % 40)
      const creditFromSubscription = Math.floor((totalCents * (40 + ((index * 7) % 30))) / 100)
      const creditFromGrant = Math.floor((totalCents * ((index * 11) % 25)) / 100)
      buckets.push({
        from: new Date(start).toISOString(),
        to: new Date(start + stepMs).toISOString(),
        creditFromSubscription,
        creditFromGrant,
        creditFromPurchase: totalCents - creditFromSubscription - creditFromGrant,
      })
    }
    return HttpResponse.json(globalThis.localStorage?.getItem('desktop-review-empty') === '1' ? [] : buckets)
  }),
  http.get(`${BILLING_API_URL}/organization/:organizationId/email`, async () => {
    return HttpResponse.json<OrganizationEmail[]>([
      {
        email: 'user@example.com',
        verified: true,
        owner: true,
        business: false,
        verifiedAt: new Date(),
      },
    ])
  }),
  http.get(`${BILLING_API_URL}/organization/:organizationId/invoices`, async ({ request }) => {
    const url = new URL(request.url)
    const page = parseInt(url.searchParams.get('page') || '1', 10)
    const perPage = parseInt(url.searchParams.get('perPage') || '50', 10)

    const mockInvoices: Invoice[] = [
      {
        // A standing auto-reload rule bought these off-session — the charge the
        // customer did not initiate, and the one hardest to place on a card
        // statement. The wire carries no `source`, so it is deliberately
        // indistinguishable here from the manual purchase below; that is why
        // the label is "Credits" and not "Top-up".
        id: 'inv-013',
        number: 'BOX-2026-0012',
        sequentialId: 12,
        type: 'credit',
        chargedAt: new Date('2026-01-22').toISOString(),
        totalAmountCents: 5_000,
        totalPaidCents: 5_000,
        quotaCoveredCents: 0,
        paymentStatus: 'succeeded',
        voided: false,
      },
      {
        id: 'inv-010',
        number: 'BOX-2026-0011',
        sequentialId: 11,
        type: 'credit',
        chargedAt: new Date('2026-01-14').toISOString(),
        totalAmountCents: 10_000,
        totalPaidCents: 10_000,
        quotaCoveredCents: 0,
        paymentStatus: 'succeeded',
        voided: false,
      },
      {
        id: 'inv-011',
        number: 'BOX-2026-0010',
        sequentialId: 10,
        type: 'one_off',
        // The upgrade that granted 548.37 of quota cost this much to buy.
        chargedAt: new Date('2026-01-09').toISOString(),
        totalAmountCents: 4_231,
        totalPaidCents: 4_231,
        quotaCoveredCents: 0,
        paymentStatus: 'succeeded',
        voided: false,
      },
      {
        id: 'inv-012',
        number: 'BOX-2026-0009',
        sequentialId: 9,
        type: 'subscription',
        chargedAt: new Date('2026-01-05').toISOString(),
        totalAmountCents: 25_000,
        totalPaidCents: 0,
        quotaCoveredCents: 0,
        paymentStatus: 'pending',
        voided: false,
      },
      {
        id: 'inv-001',
        number: 'INV-2026-001',
        sequentialId: 1,
        type: 'advance_charges',
        chargedAt: new Date('2026-01-01').toISOString(),
        totalAmountCents: 9847,
        totalPaidCents: 1_847,
        quotaCoveredCents: 8_000,
        paymentStatus: 'succeeded',
        voided: false,
      },
      {
        id: 'inv-004',
        number: 'INV-2025-010',
        sequentialId: 10,
        type: 'advance_charges',
        chargedAt: new Date('2025-10-01').toISOString(),
        totalAmountCents: 12150,
        totalPaidCents: 0,
        quotaCoveredCents: 12_150,
        paymentStatus: 'succeeded',
        voided: false,
      },
      {
        id: 'inv-009',
        number: 'INV-2030-010',
        sequentialId: 10,
        type: 'advance_charges',
        chargedAt: new Date('2025-10-01').toISOString(),
        totalAmountCents: 12150,
        totalPaidCents: 2_150,
        quotaCoveredCents: 10_000,
        paymentStatus: 'succeeded',
        voided: true,
      },
      {
        id: 'inv-005',
        number: 'INV-2025-009',
        sequentialId: 9,
        type: 'advance_charges',
        chargedAt: new Date('2025-09-01').toISOString(),
        totalAmountCents: 8900,
        // Nothing reached the card, which is what the Amount column reports.
        totalPaidCents: 0,
        quotaCoveredCents: 0,
        paymentStatus: 'failed',
        voided: false,
      },
      // A year of ordinary months underneath, so the page fills and pages.
      ...buildInvoiceHistory(),
    ]

    // Mirror Commerce: no `type` means settlements only, `all` means every
    // kind, otherwise the named subset. Without this the mock cannot show the
    // difference the billing history exists to make visible.
    const requestedTypes = url.searchParams.get('type')
    const visibleInvoices = newestFirst(
      requestedTypes === 'all'
        ? mockInvoices
        : mockInvoices.filter((invoice) => (requestedTypes?.split(',') ?? ['advance_charges']).includes(invoice.type)),
    )

    const startIndex = (page - 1) * perPage
    const endIndex = startIndex + perPage
    const paginatedItems =
      globalThis.localStorage?.getItem('desktop-review-empty') === '1'
        ? []
        : visibleInvoices.slice(startIndex, endIndex)
    const totalItems = globalThis.localStorage?.getItem('desktop-review-empty') === '1' ? 0 : visibleInvoices.length
    const totalPages = Math.ceil(totalItems / perPage)

    return HttpResponse.json<PaginatedInvoices>({
      items: paginatedItems,
      totalItems,
      totalPages,
    })
  }),
  http.get(`${BILLING_API_URL}/organization/:organizationId/wallet/transactions`, async ({ request }) => {
    const url = new URL(request.url)
    const page = parseInt(url.searchParams.get('page') || '1', 10)
    const perPage = parseInt(url.searchParams.get('perPage') || '10', 10)
    const settledAt = '2026-08-30T10:00:00.000Z'
    const transactions: WalletTransaction[] = [
      {
        id: 'txn-top-up',
        direction: 'inbound',
        kind: 'purchased',
        status: 'settled',
        source: 'manual',
        amountCents: 10_000,
        name: null,
        subscriptionCreditKind: null,
        createdAt: '2026-08-30T10:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-auto-top-up',
        direction: 'inbound',
        kind: 'purchased',
        status: 'pending',
        source: 'threshold',
        amountCents: 5_000,
        name: null,
        subscriptionCreditKind: null,
        createdAt: '2026-08-29T10:00:00.000Z',
        settledAt: null,
      },
      {
        id: 'txn-usage',
        direction: 'outbound',
        kind: 'invoiced',
        status: 'settled',
        source: 'interval',
        amountCents: 2_437,
        name: 'Usage settlement INV-2026-001',
        subscriptionCreditKind: null,
        createdAt: '2026-08-28T10:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-subscription',
        direction: 'inbound',
        kind: 'granted',
        status: 'settled',
        source: 'interval',
        amountCents: 25_000,
        name: 'Pro monthly quota',
        subscriptionCreditKind: 'cycle',
        createdAt: '2026-08-27T10:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-coupon',
        direction: 'inbound',
        kind: 'granted',
        status: 'settled',
        source: 'manual',
        amountCents: 1_000,
        name: 'Coupon SAVE10',
        subscriptionCreditKind: null,
        createdAt: '2026-08-26T10:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-upgrade',
        direction: 'inbound',
        kind: 'granted',
        status: 'settled',
        source: 'manual',
        amountCents: 15_000,
        name: 'Pro upgrade quota',
        subscriptionCreditKind: 'upgrade',
        createdAt: '2026-08-25T18:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-signup',
        direction: 'inbound',
        kind: 'granted',
        status: 'settled',
        source: 'manual',
        amountCents: 2_500,
        name: 'Signup credit',
        subscriptionCreditKind: null,
        createdAt: '2026-08-25T16:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-goodwill',
        direction: 'inbound',
        kind: 'granted',
        status: 'settled',
        source: 'manual',
        amountCents: 1_500,
        name: 'Goodwill adjustment',
        subscriptionCreditKind: null,
        createdAt: '2026-08-25T14:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-promotion',
        direction: 'inbound',
        kind: 'granted',
        status: 'settled',
        source: 'manual',
        amountCents: 2_000,
        name: 'Launch promotion',
        subscriptionCreditKind: null,
        createdAt: '2026-08-25T12:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-restore',
        direction: 'inbound',
        kind: 'granted',
        status: 'settled',
        source: 'manual',
        amountCents: 650,
        name: 'Restored subscription credit for BOX-2026-0002',
        subscriptionCreditKind: 'void_restore',
        createdAt: '2026-08-25T10:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-restored-funds',
        direction: 'inbound',
        kind: 'granted',
        status: 'settled',
        source: 'manual',
        amountCents: 850,
        name: 'Voided BOX-2026-0002',
        subscriptionCreditKind: null,
        createdAt: '2026-08-25T08:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-expired',
        direction: 'outbound',
        kind: 'expired',
        status: 'settled',
        source: 'interval',
        amountCents: 3_200,
        name: 'Unused monthly quota',
        subscriptionCreditKind: null,
        createdAt: '2026-08-24T10:00:00.000Z',
        settledAt,
      },
      {
        id: 'txn-failed-top-up',
        direction: 'inbound',
        kind: 'purchased',
        status: 'failed',
        source: 'manual',
        amountCents: 10_000,
        name: null,
        subscriptionCreditKind: null,
        createdAt: '2026-08-23T10:00:00.000Z',
        settledAt: null,
      },
      // The same year of ordinary months as the invoice feed: the cycle grant
      // that funds the plan and the usage that draws it back down.
      ...buildWalletHistory(),
    ]
    const ledger = globalThis.localStorage?.getItem('desktop-review-empty') === '1' ? [] : newestFirst(transactions)
    const start = (page - 1) * perPage

    return HttpResponse.json<PaginatedWalletTransactions>({
      items: ledger.slice(start, start + perPage),
      totalItems: ledger.length,
      totalPages: Math.ceil(ledger.length / perPage),
    })
  }),
  http.post(`${BILLING_API_URL}/organization/:organizationId/wallet/top-up`, async () => {
    return HttpResponse.json<PaymentUrl>({
      url: `https://checkout.stripe.com/pay/cs_test_${Date.now()}`,
    })
  }),
]

// Reset after every handler factory has seeded its resources, including CI runners.
if (newUserPreview) {
  MOCK_BOXES.splice(0)
  MOCK_PAGINATED_BOXES.items = MOCK_BOXES
  MOCK_PAGINATED_BOXES.total = 0
}
