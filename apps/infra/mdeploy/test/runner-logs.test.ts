import { readFileSync } from 'node:fs'
import { load } from 'js-yaml'
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import test from 'node:test'
import { gunzipSync } from 'node:zlib'
import { runnerLogConfig } from '../stack/runner-log-config.ts'
import { runnerLogPolicy } from '../stack/runner-log-service.ts'

test('the installed reader scopes its inputs, isolates state and marks every OTLP request', () => {
  const { validate, enforce } = runnerLogPolicy(true)
  for (const input of [validate, enforce]) {
    const parsed = spawnSync('bash', ['-n'], { input })
    assert.equal(parsed.status, 0, parsed.stderr.toString())
  }
  const encoded = /printf %s '([A-Za-z0-9+/=]+)' \| base64 -d/.exec(enforce)?.[1]
  assert.ok(encoded, 'expected a compressed reader configuration in the installer')
  const config = JSON.parse(gunzipSync(Buffer.from(encoded, 'base64')).toString())
  assert.equal(config.extensions.file_storage.fsync, true)
  for (const [name, path] of [['runtime', 'logs/boxlite.log'], ['shim', 'boxes/*/logs/boxlite-shim.log']]) {
    const reader = config.receivers['filelog/' + name]
    assert.equal(reader.start_at, 'end')
    assert.equal(reader.storage, 'file_storage')
    assert.equal(reader.include[0], '${env:RUNNER_HOME}/' + path)
    assert.equal(reader.resource['service.name'], 'boxlite-' + name)
  }
  const exporter = config.exporters.otlp_http
  assert.deepEqual(exporter.headers, { 'X-BoxLite-Log-Source': 'internal' })
  assert.equal(exporter.sending_queue.sizer, 'bytes')
  assert.equal(exporter.sending_queue.queue_size, 268435456)
  assert.equal(exporter.sending_queue.block_on_overflow, true)
  assert.deepEqual(config.service.pipelines.logs.processors, ['transform'])
  assert.match(enforce, /--feature-gates=\+stanza.synchronousLogEmitter/)
})

test('disabling diagnostics stops only the reader and leaves an inactive host alone', () => {
  const { validate, enforce } = runnerLogPolicy(false)
  const run = (script: string, active: boolean) => spawnSync('/bin/bash', ['-c', `
    systemctl() {
      case "$1" in
        is-active|is-enabled) return ${active ? 0 : 1} ;;
        *) echo "$*" ;;
      esac
    }
    ${script}`], { env: { PATH: '/nonexistent' }, encoding: 'utf8' })
  assert.equal(run(validate, false).status, 100)
  assert.equal(run(validate, true).status, 101)
  const stopped = run(enforce, true)
  assert.equal(stopped.status, 100)
  assert.equal(stopped.stdout.trim(), 'disable --now boxlite-runner-logs')
  assert.equal(stopped.stderr, '')
})

test('the reader marker selects only the internal ClickHouse exporter', () => {
  const yaml = (name: string) =>
    load(readFileSync(new URL('../../../otel-collector/' + name, import.meta.url), 'utf8')) as any
  const overlay = yaml('internal-logs.yaml')
  const pipelines = overlay.service.pipelines
  assert.equal(yaml('config.yaml').receivers.otlp.protocols.http.include_metadata, true)
  assert.deepEqual(pipelines.logs.exporters, ['routing'])
  assert.deepEqual(overlay.connectors.routing.default_pipelines, ['logs/ordinary'])
  const headers = JSON.parse(runnerLogConfig()).exporters.otlp_http.headers
  const marker = Object.entries(headers)[0]
  assert.ok(marker, 'expected an internal routing header')
  const [name, value] = marker
  assert.deepEqual(overlay.connectors.routing.table, [{
    context: 'request', condition: `request["${name}"] == "${value}"`, pipelines: ['logs/internal'],
  }])
  assert.deepEqual(pipelines['logs/internal'], { receivers: ['routing'], exporters: ['clickhouse/internal'] })
  assert.equal(overlay.exporters['clickhouse/internal'].logs_table_name, 'otel_internal_logs')
})
