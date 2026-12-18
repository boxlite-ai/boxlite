/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { Test } from '@nestjs/testing'
import { execFileSync, spawn } from 'node:child_process'
import { renameSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { ApiKeyStrategy } from '../../../auth/api-key.strategy'
import { CombinedAuthGuard } from '../../../auth/combined-auth.guard'
import { ProxyBootController } from '../../controllers/proxy-boot.controller'
import { Runner } from '../../entities/runner.entity'
import { ProxyBootStore } from '../proxy-boot.store'
import { ProxyRouteService } from '../proxy-route.service'

// Use a dedicated loopback trust root. Only the fixture Runner can authenticate
// here. The controller still rechecks its registration under the SQL lock.
export async function withV2Runner(
  runner: Runner,
  store: ProxyBootStore,
  routes: ProxyRouteService,
  verify: (probe: (id: string, mode: 'read' | 'write') => Promise<string>) => Promise<void>,
  archiveDirectory?: string,
) {
  const directory = mkdtempSync(join(tmpdir(), 'boxlite-poll-'))
  const key = join(directory, 'key.pem')
  const cert = join(directory, 'cert.pem')
  const stop = join(directory, 'stop')
  try {
    execFileSync(
      'openssl',
      [
        'req',
        '-x509',
        '-newkey',
        'rsa:2048',
        '-nodes',
        '-days',
        '1',
        '-subj',
        '/CN=localhost',
        '-addext',
        'subjectAltName=IP:127.0.0.1',
        '-keyout',
        key,
        '-out',
        cert,
      ],
      { stdio: 'ignore' },
    )
    let ready = false
    const module = await Test.createTestingModule({
      controllers: [ProxyBootController],
      providers: [
        { provide: ProxyBootStore, useValue: store },
        { provide: ProxyRouteService, useValue: routes },
        {
          provide: ApiKeyStrategy,
          useValue: {
            validateRunner: (token: string) => {
              if (token !== runner.apiKey) return null
              ready = true
              return { role: 'runner', runnerId: runner.id, runner }
            },
          },
        },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({ canActivate: () => true })
      .compile()
    const app = module.createNestApplication({
      logger: false,
      httpsOptions: { cert: readFileSync(cert), key: readFileSync(key) },
    })
    try {
      await app.listen(0, '127.0.0.1')
      const child = spawn('make', ['SETUP_DONE=1', 'test:apps:runner', 'FILTER=^TestProtectedRunnerExternalControl$'], {
        cwd: resolve(__dirname, '../../../../../..'),
        env: {
          ...process.env,
          ENVIRONMENT: 'development',
          BOXLITE_TEST_MIGRATION_STORE: archiveDirectory ?? '',
          RUNNER_DOMAIN: 'runner.example.invalid',
          BOXLITE_API_URL: await app.getUrl(),
          BOXLITE_RUNNER_TOKEN: runner.apiKey,
          TLS_CERT_FILE: cert,
          BOXLITE_TEST_PROTECTED_RUNTIME_HOME: join(directory, 'runtime'),
          BOXLITE_TEST_PROTECTED_RUNNER_STOP_FILE: stop,
        },
        stdio: ['ignore', 'pipe', 'ignore'],
      })
      let diagnostic = ''
      child.stdout.on('data', (data) => {
        const reason = String(data).match(/proxy_external_test.go:\d+: (probe [^\n]{1,200})/)
        if (reason) diagnostic = reason[1]
      })
      const finished = new Promise<number | null>((resolve, reject) => {
        child.once('error', reject)
        child.once('exit', resolve)
      })
      let status: number | null
      try {
        const until = Date.now() + 60_000
        while (!ready && child.exitCode === null && Date.now() < until) await delay(100)
        if (!ready) throw new Error('V2 poller did not connect')
        await verify(async (id, mode) => {
          const name = stop + '.' + mode
          writeFileSync(name + '.tmp', id)
          renameSync(name + '.tmp', name)
          const until = Date.now() + 10000
          while (child.exitCode === null && Date.now() < until) {
            if (existsSync(name + '.digest')) {
              const digest = readFileSync(name + '.digest', 'utf8')
              if (/^[0-9a-f]{64} /.test(digest)) return digest
            }
            await delay(50)
          }
          throw new Error('V2 migration guest file check failed')
        })
      } finally {
        writeFileSync(stop, '')
        status = await finished
      }
      if (status !== 0) throw new Error('V2 Runner fixture failed ' + diagnostic)
    } finally {
      await app.close()
    }
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
}
