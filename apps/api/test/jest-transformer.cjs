/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

// With isolatedModules, TypeScript cannot see imported types, so it guards each decorator type:
//   typeof (_a = typeof X !== "undefined" && X) === "function" ? _a : Object
// Istanbul would count those guards as untested branches of the decorated line.
const { createHash } = require('node:crypto')
const { readFileSync } = require('node:fs')
const { default: tsJest } = require('ts-jest')

const GENERATED_TYPE_GUARD = /typeof \(_\w+ = typeof /g
const ownVersion = createHash('sha256').update(readFileSync(__filename)).digest('hex')

module.exports = {
  createTransformer(options) {
    const transformer = tsJest.createTransformer(options)
    const process = transformer.process.bind(transformer)
    const getCacheKey = transformer.getCacheKey.bind(transformer)

    transformer.process = (...args) => {
      const result = process(...args)
      return { ...result, code: result.code.replace(GENERATED_TYPE_GUARD, '/* istanbul ignore next */ $&') }
    }
    // Jest keys cached output on this value, so an edit here must change it.
    transformer.getCacheKey = (...args) => getCacheKey(...args) + ownVersion
    return transformer
  },
}
