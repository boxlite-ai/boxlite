// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

const schema = readFileSync(new URL('../box-metric.sql', import.meta.url), 'utf8')
const start = Date.now() - 600_000

// Run each case in a separate ClickHouse Local database. No server or credentials.
function query(sql) {
  const dir = mkdtempSync(join(tmpdir(), 'box-metric-'))
  try {
    const output = execFileSync('clickhouse', [
      'local', '--path', dir, '--output-format', 'JSONEachRow', '--output_format_json_quote_64bit_integers=1',
      '--query', schema + '\n' + sql,
    ], { cwd: dir, encoding: 'utf8' }).trim()
    return output ? output.split('\n').map(line => JSON.parse(line)) : []
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}

test('seven-day retention belongs to the Box table, partitioned by UTC day', () => {
  const [table] = query("SELECT engine, partition_key, sorting_key, create_table_query FROM system.tables WHERE database='otel' AND name='box_metric'")
  assert.equal(table.engine, 'MergeTree')
  assert.equal(table.partition_key, 'toDate(timestamp)')
  assert.equal(table.sorting_key, 'organization_id, box_id, timestamp')
  assert.match(table.create_table_query, /TTL .*toIntervalDay\(7\)/)
  assert.match(table.create_table_query, /ttl_only_drop_parts = 1/)
})

test('stores nullable resource readings and 64-bit byte counters without losing precision', () => {
  const [row] = query(`
    INSERT INTO otel.box_metric VALUES
      ('org-a', 'box-a', fromUnixTimestamp64Milli(${start}), NULL, 0, 1024, NULL, NULL, 9007199254741025, 40);
    SELECT organization_id, box_id, cpu_percent, memory_bytes, memory_total_bytes, disk_used_bytes, disk_total_bytes, network_bytes_sent, network_bytes_received
    FROM otel.box_metric
  `)
  assert.equal(row.organization_id, 'org-a')
  assert.equal(row.box_id, 'box-a')
  assert.equal(row.cpu_percent, null)
  assert.equal(row.memory_bytes, '0')
  assert.equal(row.memory_total_bytes, '1024')
  assert.equal(row.disk_used_bytes, null)
  assert.equal(row.disk_total_bytes, null)
  assert.equal(row.network_bytes_sent, '9007199254741025')
  assert.equal(row.network_bytes_received, '40')
})
