// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

const schema = readFileSync(new URL('../box-metric.sql', import.meta.url), 'utf8')
const history = readFileSync(new URL('../../../api/src/assets/box-metric-history.sql', import.meta.url), 'utf8')
const start = Date.now() - 600_000
const day = 86_400_000

// Run each case in a separate ClickHouse Local database. No server or credentials.
function query(sql, from = start, to = start + 300_000) {
  const dir = mkdtempSync(join(tmpdir(), 'box-metric-'))
  try {
    const output = execFileSync('clickhouse', [
      'local', '--path', dir, '--output-format', 'JSONEachRow', '--output_format_json_quote_64bit_integers=1',
      '--param_org=org-a', '--param_box=box-a', `--param_from_ms=${from}`, `--param_to_ms=${to}`,
      '--query', schema + '\n' + sql,
    ], { cwd: dir, encoding: 'utf8' }).trim()
    return output ? output.split('\n').map(line => JSON.parse(line)) : []
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}

function sample(ms, rx, tx, cpu = 0, org = 'org-a', box = 'box-a') {
  return `('${org}', '${box}', fromUnixTimestamp64Milli(${ms}), ${cpu}, 0, 1024, NULL, NULL, ${rx}, ${tx})`
}

function read(rows, from, to) {
  return query(`INSERT INTO otel.box_metric VALUES ${rows.join(',')};\n${history}`, from, to)
}

test('seven-day retention belongs to the Box table, partitioned by UTC day', () => {
  const [table] = query("SELECT engine, partition_key, sorting_key, create_table_query FROM system.tables WHERE database='otel' AND name='box_metric'")
  assert.equal(table.engine, 'MergeTree')
  assert.equal(table.partition_key, 'toDate(timestamp)')
  assert.equal(table.sorting_key, 'organization_id, box_id, timestamp')
  assert.match(table.create_table_query, /TTL .*toIntervalDay\(7\)/)
  assert.match(table.create_table_query, /ttl_only_drop_parts = 1/)
  assert.deepEqual(read([sample(start - 8 * day, 0, 0)], start - 9 * day), [])
})

test('scope and half-open range precede rate calculations, preserving zero and missing readings', () => {
  const rows = read([
    sample(start - 1, 1, 1),
    sample(start, 20, 2, 'NULL'),
    sample(start + 10_000, 9, 9, 30, 'org-b'),
    sample(start + 20_000, 9, 9, 30, 'org-a', 'box-b'),
    sample(start + 30_000, 80, 32, 100),
  ], start, start + 30_000)
  assert.equal(rows.length, 1)
  assert.equal(rows[0].cpu_percent, null)
  assert.equal(rows[0].memory_bytes, 0)
  assert.equal(rows[0].memory_total_bytes, '1024')
  assert.equal(rows[0].disk_used_bytes, null)
  assert.equal(rows[0].disk_total_bytes, null)
  assert.equal(rows[0].rx_bytes_per_second, null)
})

test('out-of-order retries count once and rates use actual elapsed milliseconds', () => {
  const second = sample(start + 30_500, 161, 322, 100)
  const rows = read([second, sample(start, 100, 200), second])
  assert.deepEqual(rows.map(r => [r.cpu_percent, r.rx_bytes_per_second, r.tx_bytes_per_second]),
    [[0, null, null], [100, 2, 4]])
})

test('reset, missing direction and long gaps break rates without hiding idle intervals', () => {
  const rows = read([
    sample(start, 100, 100),
    sample(start + 30_000, 1, 100),
    sample(start + 60_000, 'NULL', 130),
    sample(start + 90_000, 61, 160),
    sample(start + 150_000, 121, 220),
    sample(start + 210_001, 181, 280),
    sample(start + 240_001, 211, 280),
  ])
  assert.deepEqual(rows.map(r => [r.rx_bytes_per_second, r.tx_bytes_per_second]),
    [[null, null], [null, 0], [null, 1], [null, 1], [1, 1], [null, null], [1, 0]])
})

test('preserves whole bytes above the JavaScript integer precision limit', () => {
  const rows = read([
    sample(start, '9007199254740992', 0),
    sample(start + 30_000, '9007199254741025', 0),
  ])
  assert.equal(rows[1].rx_bytes_per_second, 1.1)
})

test('long windows aggregate after deduplication and calculate the rate before bucketing', () => {
  const anchor = Math.floor((start - day) / 300000) * 300000
  const first = sample(anchor, 10, 15, 20)
  const rows = read([first, first, sample(anchor + 30000, 70, 45, 80)], anchor, anchor + day)
  assert.equal(rows.length, 1)
  assert.equal(rows[0].cpu_percent, 50)
  assert.equal(rows[0].peak_cpu_percent, 80)
  assert.equal(rows[0].rx_bytes_per_second, 2)
  assert.equal(rows[0].tx_bytes_per_second, 1)
})
