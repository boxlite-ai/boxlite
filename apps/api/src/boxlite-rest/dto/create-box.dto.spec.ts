/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import 'reflect-metadata'
import { ValidationPipe } from '@nestjs/common'
import { validate } from 'class-validator'
import { plainToInstance } from 'class-transformer'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { parse } from 'yaml'
import { CreateBoxDto, OutboundNetworkSpecDto } from './create-box.dto'
import { completeCreateOutboundPolicy, createBoxToCreateBox } from '../mappers/box-to-box.mapper'

// A box with 0 vCPUs can never boot (libkrun set_vm_config(0, ...) -> EINVAL),
// so the create endpoint must reject undersized resources at the request
// boundary. These assert the @Min constraints stay wired on CreateBoxDto —
// drop a decorator and the matching case goes red. (The global ValidationPipe
// in main.ts turns these constraint violations into HTTP 400s; that wiring is
// verified live, not here.)
describe('CreateBoxDto cpu ceiling', () => {
  it('rejects cpus past the guest kernel limit with a max constraint', async () => {
    const errors = await validate(plainToInstance(CreateBoxDto, { cpus: 17 }))

    const fieldError = errors.find((e) => e.property === 'cpus')
    expect(fieldError?.constraints).toHaveProperty('max')
  })

  it('accepts cpus exactly at the guest kernel limit', async () => {
    const errors = await validate(plainToInstance(CreateBoxDto, { cpus: 16 }))

    expect(errors).toHaveLength(0)
  })
})

describe('CreateBoxDto resource minimums', () => {
  it.each([
    ['cpus', { cpus: 0 }],
    ['memory_mib', { memory_mib: 127 }],
    ['disk_size_gb', { disk_size_gb: 0 }],
  ])('rejects undersized %s with a min constraint', async (field, body) => {
    const errors = await validate(plainToInstance(CreateBoxDto, body))

    const fieldError = errors.find((e) => e.property === field)
    expect(fieldError?.constraints).toHaveProperty('min')
  })

  it('accepts values exactly at the minimum boundary', async () => {
    const errors = await validate(plainToInstance(CreateBoxDto, { cpus: 1, memory_mib: 128, disk_size_gb: 1 }))

    expect(errors).toHaveLength(0)
  })

  it('accepts a request that omits resource fields (engine defaults)', async () => {
    const errors = await validate(plainToInstance(CreateBoxDto, { image: 'alpine:3.23' }))

    expect(errors).toHaveLength(0)
  })
})

// Memory and disk retain integer storage; CPU allocations may be fractional.
describe('CreateBoxDto resource integrality', () => {
  it.each([
    ['memory_mib', { memory_mib: 256.5 }],
    ['disk_size_gb', { disk_size_gb: 1.5 }],
  ])('rejects fractional %s with an isInt constraint', async (field, body) => {
    const errors = await validate(plainToInstance(CreateBoxDto, body))

    const fieldError = errors.find((error) => error.property === field)
    expect(fieldError?.constraints).toHaveProperty('isInt')
  })
})

describe('CreateBoxDto lifecycle policy', () => {
  it('accepts second-based lifecycle fields', async () => {
    const errors = await validate(plainToInstance(CreateBoxDto, { auto_stop: 900, auto_delete: 604800 }))

    expect(errors).toHaveLength(0)
  })

  it('accepts the auto-resume switch', async () => {
    const errors = await validate(plainToInstance(CreateBoxDto, { auto_resume: false }))

    expect(errors).toHaveLength(0)
  })

  it('rejects a non-boolean auto_resume', async () => {
    const errors = await validate(plainToInstance(CreateBoxDto, { auto_resume: 'false' }))

    expect(errors.find((error) => error.property === 'auto_resume')?.constraints).toHaveProperty('isBoolean')
  })

  it.each([
    ['auto_stop', -1],
    ['auto_delete', -2],
  ])('rejects invalid %s values', async (field, value) => {
    const errors = await validate(plainToInstance(CreateBoxDto, { [field]: value }))

    expect(errors.find((error) => error.property === field)?.constraints).toHaveProperty('min')
  })
})

describe('CreateBoxDto network validation', () => {
  function outboundDto(boundary: string, policy: object) {
    return boundary === 'update'
      ? plainToInstance(OutboundNetworkSpecDto, policy)
      : plainToInstance(CreateBoxDto, { network: boundary === 'legacy create' ? policy : { outbound: policy } })
  }

  it.each(['nested create', 'legacy create', 'update'])(
    'rejects disabled outbound rules at the %s boundary',
    async (boundary) => {
      const errors = await validate(outboundDto(boundary, { mode: 'disabled', allow_net: ['example.com'] }))
      expect(JSON.stringify(errors)).toContain('disabled outbound cannot include allow_net')
    },
  )

  it.each(['nested create', 'legacy create', 'update'])(
    'accepts disabled outbound without rules at the %s boundary',
    async (boundary) => {
      for (const policy of [{ mode: 'disabled' }, { mode: 'disabled', allow_net: [] }]) {
        expect(await validate(outboundDto(boundary, policy))).toHaveLength(0)
      }
    },
  )

  it('accepts supported allow_net entry types', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        network: {
          outbound: {
            mode: 'enabled',
            allow_net: ['api.openai.com', '*.anthropic.com', '192.168.1.1', '10.0.0.0/8'],
          },
        },
      }),
    )

    expect(errors).toHaveLength(0)
  })

  it.each(['', 'https://api.openai.com', '*example.com', 'api..openai.com', '10.0.0.0/33', '999.0.0.1'])(
    'rejects invalid allow_net entry %s',
    async (entry) => {
      const errors = await validate(
        plainToInstance(CreateBoxDto, {
          network: {
            outbound: {
              mode: 'enabled',
              allow_net: [entry],
            },
          },
        }),
      )

      expect(JSON.stringify(errors)).toContain('isNetworkAllowEntry')
    },
  )

  it('rejects more than ten allow_net entries in the legacy flat shape', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        network: {
          mode: 'enabled',
          allow_net: Array.from({ length: 11 }, (_, index) => `api-${index}.example.com`),
        },
      }),
    )

    expect(JSON.stringify(errors)).toContain('arrayMaxSize')
  })

  it('rejects unsupported network modes', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        network: { outbound: { mode: 'public' } },
      }),
    )

    expect(JSON.stringify(errors)).toContain('isIn')
  })

  it.each([
    ['mode', { mode: 'disabled' }, { outbound: { mode: 'disabled' } }],
    ['allow_net', { allow_net: ['api.openai.com'] }, { outbound: { mode: 'enabled', allow_net: ['api.openai.com'] } }],
  ])('accepts deprecated legacy flat network.%s, normalized to %j', async (_field, network, expected) => {
    const instance = plainToInstance(CreateBoxDto, { network })
    const errors = await validate(instance)

    expect(errors).toEqual([])
    expect(instance.network).toMatchObject(expected)
  })

  it('rejects legacy flat fields mixed with nested outbound/inbound', () => {
    expect(() =>
      plainToInstance(CreateBoxDto, {
        network: { mode: 'enabled', outbound: { mode: 'disabled' } },
      }),
    ).toThrow('network must not mix legacy top-level fields with nested outbound/inbound fields')
  })

  // `network: []` is deliberately absent here: it was accepted before the
  // split and stays accepted (see the request-pipeline tests below).
  it.each([
    ['network', [{ mode: 'enabled' }]],
    ['network.outbound', { outbound: [] }],
    ['network.inbound', { inbound: [] }],
  ])('rejects array-valued %s', async (_field, network) => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        network,
      }),
    )

    expect(JSON.stringify(errors)).toContain('isObject')
  })

  it.each(['enabled', 'disabled'])('accepts inbound.mode=%s', async (mode) => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        network: { outbound: { mode: 'enabled' }, inbound: { mode } },
      }),
    )

    expect(errors).toHaveLength(0)
  })

  it('rejects unsupported inbound.mode values', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        network: { outbound: { mode: 'enabled' }, inbound: { mode: 'shared' } },
      }),
    )

    expect(JSON.stringify(errors)).toContain('isIn')
  })

  // No layer enforces an inbound allowlist yet, so a non-empty allow_net
  // is rejected outright — under either mode — rather than accepted as a
  // restriction that silently doesn't apply.
  it.each(['enabled', 'disabled'])('rejects a non-empty inbound.allow_net under mode=%s', async (mode) => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        network: {
          outbound: { mode: 'enabled' },
          inbound: { mode, allow_net: ['10.0.0.0/8'] },
        },
      }),
    )

    expect(JSON.stringify(errors)).toContain('isUnsupportedInboundAllowNet')
  })

  it('accepts an explicitly empty inbound.allow_net', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        network: {
          outbound: { mode: 'enabled' },
          inbound: { mode: 'enabled', allow_net: [] },
        },
      }),
    )

    expect(errors).toHaveLength(0)
  })
})

describe('CreateBoxDto managed volumes', () => {
  function getReadOnlyConstraints(errors: Awaited<ReturnType<typeof validate>>) {
    return errors
      .find((error) => error.property === 'volumes')
      ?.children?.[0]?.children?.find((error) => error.property === 'read_only')?.constraints
  }

  it('accepts a managed volume mount by id and by name', async () => {
    for (const managed_volume of ['volume-123', 'customer-data']) {
      const errors = await validate(
        plainToInstance(CreateBoxDto, {
          volumes: [{ managed_volume, guest_path: '/data', read_only: false }],
        }),
      )

      expect(errors).toHaveLength(0)
    }
  })

  it('rejects a volume mount with no managed_volume', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        volumes: [{ guest_path: '/data', read_only: false }],
      }),
    )

    expect(JSON.stringify(errors)).toContain('isString')
  })

  it('rejects an empty managed_volume', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        volumes: [{ managed_volume: '', guest_path: '/data' }],
      }),
    )

    expect(JSON.stringify(errors)).toContain('isNotEmpty')
  })

  // This API mounts managed volumes only. A path here would name the server's
  // filesystem, so it gets a message that says so rather than a "not found"
  // for a volume the caller never meant to reference.
  it.each(['/host/data', './data', '../data', '~/data', 'C:\\data', 'D:/data', '\\\\server\\share'])(
    'rejects the host path %s with a host-bind message',
    async (managed_volume) => {
      const errors = await validate(
        plainToInstance(CreateBoxDto, {
          volumes: [{ managed_volume, guest_path: '/data' }],
        }),
      )

      expect(JSON.stringify(errors)).toContain('host bind mounts are not supported')
    },
  )

  it('still accepts a name that merely contains a dot or dash', async () => {
    for (const managed_volume of ['my.data', 'my-data', 'a.b-c_d']) {
      const errors = await validate(
        plainToInstance(CreateBoxDto, {
          volumes: [{ managed_volume, guest_path: '/data' }],
        }),
      )

      expect(errors).toHaveLength(0)
    }
  })

  it('accepts read-only cloud volume mounts now that the backend supports them', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        volumes: [{ managed_volume: 'volume-123', guest_path: '/data', read_only: true }],
      }),
    )

    expect(errors).toHaveLength(0)
  })

  it('rejects null read_only values', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        volumes: [{ managed_volume: 'volume-123', guest_path: '/data', read_only: null }],
      }),
    )

    expect(getReadOnlyConstraints(errors)).toHaveProperty('isBoolean')
  })

  it('treats an empty mounts array as absent', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        volumes: [{ managed_volume: 'workspace', guest_path: '/workspace' }],
        mounts: [],
      }),
    )
    expect(errors).toHaveLength(0)
  })

  it('accepts a volume mount with a non-empty sub_path', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        mounts: [{ type: 'volume', source: 'workspace', target: '/workspace', sub_path: 'team/backend' }],
      }),
    )

    expect(errors).toHaveLength(0)
  })

  it('rejects bind, empty sub_path, null sub_path, and mixed mount shapes', async () => {
    for (const mounts of [
      [{ type: 'bind', source: '/host/data', target: '/data' }],
      [{ type: 'volume', source: 'workspace', target: '/workspace', sub_path: '' }],
      [{ type: 'volume', source: 'workspace', target: '/workspace', sub_path: null }],
    ]) {
      const errors = await validate(plainToInstance(CreateBoxDto, { mounts }))
      expect(errors.length).toBeGreaterThan(0)
    }

    const mixed = await validate(
      plainToInstance(CreateBoxDto, {
        volumes: [{ managed_volume: 'workspace', guest_path: '/workspace' }],
        mounts: [{ type: 'volume', source: 'workspace', target: '/workspace' }],
      }),
    )
    expect(JSON.stringify(mixed)).toContain('oneMountRequestShape')
  })
})

// The DTO-level cases above call plainToInstance directly. This block drives
// the same ValidationPipe main.ts installs, so it proves an already-deployed
// client's request survives the whole request pipeline — the DTO shape
// changed, the accepted wire format did not.
describe('CreateBoxDto legacy network compatibility through the request pipeline', () => {
  const pipe = new ValidationPipe({ transform: true })
  const meta = { type: 'body' as const, metatype: CreateBoxDto }

  it('accepts the pre-split flat shape and normalizes it to outbound', async () => {
    const dto: CreateBoxDto = await pipe.transform(
      { image: 'alpine:latest', network: { mode: 'enabled', allow_net: ['api.openai.com'] } },
      meta,
    )

    expect(dto.network?.outbound?.mode).toBe('enabled')
    expect(dto.network?.outbound?.allow_net).toEqual(['api.openai.com'])
  })

  it('accepts the pre-split flat disabled mode', async () => {
    const dto: CreateBoxDto = await pipe.transform({ image: 'alpine:latest', network: { mode: 'disabled' } }, meta)

    expect(dto.network?.outbound?.mode).toBe('disabled')
  })

  it('accepts the nested shape', async () => {
    const dto: CreateBoxDto = await pipe.transform(
      { image: 'alpine:latest', network: { outbound: { mode: 'disabled' }, inbound: { mode: 'disabled' } } },
      meta,
    )

    expect(dto.network?.outbound?.mode).toBe('disabled')
    expect(dto.network?.inbound?.mode).toBe('disabled')
  })

  // The one payload the added @IsObject() would otherwise have started
  // rejecting: an empty array passed the old @ValidateNested()-only field and
  // behaved like an absent `network`.
  it('still accepts an empty array for network, treating it as absent', async () => {
    const dto: CreateBoxDto = await pipe.transform({ image: 'alpine:latest', network: [] }, meta)

    expect(dto.network).toBeUndefined()
  })

  it('rejects a non-empty array for network, as before', async () => {
    await expect(pipe.transform({ image: 'alpine:latest', network: [{ mode: 'enabled' }] }, meta)).rejects.toThrow()
  })
})

describe('REST complete outbound creation classification', () => {
  const pipe = new ValidationPipe({ transform: true, whitelist: true, forbidNonWhitelisted: true })
  const meta = { type: 'body' as const, metatype: CreateBoxDto }
  const rules = (count: number) => Array.from({ length: count }, (_, index) => `host-${index}.example`)
  const parseNetwork = (network: unknown) => pipe.transform({ image: 'alpine:latest', network }, meta)

  it.each([
    [{ allow_net: rules(10) }, false],
    [{ allow_net: rules(11) }, true],
    [{ allow_net: rules(64) }, true],
    [{ allow_net: ['example.com:443'] }, true],
    [{ allow_net: ['::ffff:192.0.2.8'] }, true],
    [{ allow_net: ['::ffff:192.0.2.8/120'] }, true],
    [{ allow_net: ['0:0:0:0:0:ffff:c000:20a'] }, true],
    [{ allow_net: ['2606:4700::beef'] }, true],
    [{ allow_net: ['2606:4700::/32'] }, true],
    [{ deny_net: [] }, true],
    [{ deny_net: ['example.com'] }, true],
  ])('selects the exact nested policy contract for %j', async (fields, complete) => {
    const dto = await parseNetwork({ outbound: { mode: 'enabled', ...fields }, inbound: { mode: 'enabled' } })
    expect(createBoxToCreateBox(dto).inboundEnabled).toBe(true)
    if (!complete) {
      expect(completeCreateOutboundPolicy(dto)).toBeUndefined()
      return
    }
    expect(completeCreateOutboundPolicy(dto)).toEqual({ mode: 'enabled', allow_net: [], ...fields })
    expect(createBoxToCreateBox(dto).outboundAllowNet).toBeUndefined()
  })

  it.each([
    { outbound: { mode: 'enabled', deny_net: null } },
    { outbound: { mode: 'enabled', allow_net: null, deny_net: [] } },
    { outbound: { mode: 'enabled', allow_net: rules(65) } },
    { outbound: { mode: 'enabled', deny_net: rules(65) } },
    { outbound: { mode: 'disabled', allow_net: ['example.com:443'] } },
    { mode: 'enabled', deny_net: [] },
    { mode: 'enabled', allow_net: ['example.com:443'] },
    { mode: 'enabled', allow_net: rules(11) },
  ])('rejects malformed or extended flat input %j', async (network) => {
    await expect(parseNetwork(network)).rejects.toMatchObject({ status: 400 })
  })
})

describe('REST create inbound default contract', () => {
  const pipe = new ValidationPipe({ transform: true })
  const meta = { type: 'body' as const, metatype: CreateBoxDto }

  it.each([
    ['network omitted', undefined, false],
    ['empty network', {}, false],
    ['legacy flat outbound enabled', { mode: 'enabled' }, false],
    ['legacy flat outbound disabled', { mode: 'disabled' }, false],
    ['nested outbound only', { outbound: { mode: 'enabled' } }, false],
    ['inbound enabled', { inbound: { mode: 'enabled' } }, true],
    ['inbound disabled', { inbound: { mode: 'disabled' } }, false],
  ])('maps %s to the expected inbound access', async (_label, network, expected) => {
    const dto: CreateBoxDto = await pipe.transform({ image: 'alpine:latest', network }, meta)

    expect(createBoxToCreateBox(dto).inboundEnabled).toBe(expected)
  })

  it('keeps the OpenAPI omission defaults aligned with the REST create behavior', () => {
    const spec = parse(readFileSync(resolve(__dirname, '../../../../../openapi/box.openapi.yaml'), 'utf8'))
    const schemas = spec.components.schemas

    expect(schemas.CreateBoxRequest.properties.network.default).toEqual({ inbound: { mode: 'disabled' } })
    expect(schemas.NetworkSpec.properties.inbound.default).toEqual({ mode: 'disabled' })
  })
})

// The runner always detaches, so `detach` is accepted and ignored. Refusing
// `false` is the tempting mistake and would be a breaking one:
// CreateBoxRequest::from_options sends `detach` unconditionally and
// BoxOptions::detach defaults to false, so the Rust core — and the CLI and
// every SDK riding it — puts `"detach": false` on every create that did not
// pass `-d`. Both values must validate.
describe('CreateBoxDto detach policy', () => {
  it.each([
    ['true', true],
    ['false, which is what an un-flagged first-party client sends', false],
  ])('accepts detach: %s', async (_label, detach) => {
    const errors = await validate(plainToInstance(CreateBoxDto, { image: 'alpine:latest', detach }))

    expect(errors).toHaveLength(0)
  })

  it('accepts a request that omits detach', async () => {
    const errors = await validate(plainToInstance(CreateBoxDto, { image: 'alpine:latest' }))

    expect(errors).toHaveLength(0)
  })
})

describe('CreateBoxDto secrets', () => {
  it('accepts mixed named and inline entries and rejects reference overrides', async () => {
    const inline = { name: 'private', value: 'fixture', hosts: ['private.example'], headers: { 'X-Auth': '{value}' } }
    const options = { whitelist: true, forbidNonWhitelisted: true }
    expect(
      await validate(plainToInstance(CreateBoxDto, { secrets: [inline, { secret: 'openai' }] }), options),
    ).toHaveLength(0)
    for (const reference of [
      { secret: 'openai', hosts: inline.hosts },
      { secret: 'openai', value: inline.value },
      { secret: '' },
      { secretId: 'id' },
    ]) {
      expect(await validate(plainToInstance(CreateBoxDto, { secrets: [reference] }), options)).not.toHaveLength(0)
    }
  })

  it('accepts a secret with name+value+hosts and an optional placeholder', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        secrets: [
          {
            name: 'openai',
            value: 'sk-test',
            hosts: ['api.openai.com'],
            headers: { Authorization: 'Bearer {value}' },
            placeholder: '<BOXLITE_SECRET:openai>',
          },
        ],
      }),
    )

    expect(errors).toHaveLength(0)
  })

  it('accepts a secret without a placeholder', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        secrets: [
          { name: 'openai', value: 'sk-test', hosts: ['api.openai.com'], headers: { Authorization: 'Bearer {value}' } },
        ],
      }),
    )

    expect(errors).toHaveLength(0)
  })

  it.each([
    ['missing', {}, 'isDefined'],
    ['empty', { hosts: [] }, 'arrayNotEmpty'],
    ['holding an empty entry', { hosts: [''] }, 'isNotEmpty'],
  ])('rejects a secret with hosts %s', async (_case, hosts, constraint) => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, { secrets: [{ name: 'openai', value: 'sk-test', ...hosts }] }),
    )

    expect(errors).not.toHaveLength(0)
    expect(errors[0]?.children?.[0]?.children?.[0]?.property).toBe('hosts')
    expect(errors[0]?.children?.[0]?.children?.[0]?.constraints).toHaveProperty(constraint)
    expect(JSON.stringify(errors[0]?.children?.[0]?.children?.[0]?.constraints)).not.toContain('sk-test')
  })

  it('rejects a secret missing its name', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, {
        secrets: [{ value: 'sk-test', hosts: ['api.openai.com'], headers: { Authorization: 'Bearer {value}' } }],
      }),
    )

    expect(errors).not.toHaveLength(0)
    // @ValidateNested({ each: true }) reports one child per array slot, and the
    // slot's children hold the per-property errors, so constraints sit two
    // levels below the top-level secrets error.
    expect(errors[0]?.children?.[0]?.children?.[0]?.constraints).toHaveProperty('isNotEmpty')
  })

  it('rejects a secret missing its value', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, { secrets: [{ name: 'openai', hosts: ['api.openai.com'] }] }),
    )

    expect(errors).not.toHaveLength(0)
    expect(errors[0]?.children?.[0]?.children?.[0]?.constraints).toHaveProperty('isString')
  })

  it('rejects a secret with an empty value', async () => {
    const errors = await validate(
      plainToInstance(CreateBoxDto, { secrets: [{ name: 'openai', value: '', hosts: ['api.openai.com'] }] }),
    )

    expect(errors).not.toHaveLength(0)
    expect(errors[0]?.children?.[0]?.children?.[0]?.constraints).toHaveProperty('isNotEmpty')
  })
})
