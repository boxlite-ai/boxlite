import nx from '@nx/eslint-plugin'
import baseConfig, { warningsAsErrors } from '../eslint.config.mjs'

export default warningsAsErrors([
  ...baseConfig,
  ...nx.configs['flat/react'],
  {
    files: ['**/*.ts', '**/*.tsx', '**/*.js', '**/*.jsx'],
    // Override or add rules here
    rules: {},
  },
])
