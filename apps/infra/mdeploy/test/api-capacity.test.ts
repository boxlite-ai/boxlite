import assert from 'node:assert/strict'
import test from 'node:test'
import { ApiCapacityError, assertApiClusterCapacity } from '../stack/api.ts'

test('a single CPU needs no capacity check: one worker always fits', () => {
  assert.doesNotThrow(() => assertApiClusterCapacity({ instance: { cpu: 1, memoryMiB: 512 }, environment: {} }))
  assert.doesNotThrow(() => assertApiClusterCapacity({ instance: undefined, environment: {} }))
})

test('a multi-core instance must hold one worker per CPU', () => {
  assert.doesNotThrow(() => assertApiClusterCapacity({ instance: { cpu: 2, memoryMiB: 4096 }, environment: {} }))
  assert.doesNotThrow(() => assertApiClusterCapacity({ instance: { cpu: 4, memoryMiB: 8192 }, environment: {} }))
})

test('a memory ceiling that clamps the worker count is refused at deploy time', () => {
  // 2048 MiB holds floor((0.9 x 2048 - 128) / 1152) = 1 worker: half the CPUs
  // would go unused silently without this error.
  assert.throws(
    () => assertApiClusterCapacity({ instance: { cpu: 2, memoryMiB: 2048 }, environment: {} }),
    ApiCapacityError,
  )
  assert.throws(
    () => assertApiClusterCapacity({ instance: { cpu: 4, memoryMiB: 5262 }, environment: {} }),
    ApiCapacityError,
  )
})

test('the boundary matches the runtime gate: 2703 MiB holds two workers', () => {
  assert.throws(
    () => assertApiClusterCapacity({ instance: { cpu: 2, memoryMiB: 2702 }, environment: {} }),
    ApiCapacityError,
  )
  assert.doesNotThrow(() => assertApiClusterCapacity({ instance: { cpu: 2, memoryMiB: 2703 }, environment: {} }))
})

test('an explicit API_CLUSTER_WORKERS=0 or 1 keeps the single process exempt', () => {
  for (const value of ['0', '1']) {
    assert.doesNotThrow(() =>
      assertApiClusterCapacity({ instance: { cpu: 2, memoryMiB: 512 }, environment: { API_CLUSTER_WORKERS: value } }),
    )
  }
})

test('a debugging override above one is still held to the memory gate', () => {
  assert.throws(() =>
    assertApiClusterCapacity({ instance: { cpu: 2, memoryMiB: 512 }, environment: { API_CLUSTER_WORKERS: '4' } }),
  )
})

test('the error names both fixes', () => {
  try {
    assertApiClusterCapacity({ instance: { cpu: 2, memoryMiB: 2048 }, environment: {} })
    assert.fail('the check must refuse a clamped instance')
  } catch (error) {
    assert.ok(error instanceof ApiCapacityError)
    assert.match(error.message, /instance\.memoryMiB/)
    assert.match(error.message, /API_CLUSTER_WORKERS=0/)
  }
})
