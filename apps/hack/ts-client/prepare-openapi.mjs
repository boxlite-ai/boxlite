import { readFileSync, writeFileSync } from 'node:fs'

const [input, output] = process.argv.slice(2)
const spec = JSON.parse(readFileSync(input, 'utf8'))
const operation = spec.paths['/users/me'].get

// typescript-axios turns declared headers into positional arguments before options.
operation.parameters = operation.parameters.filter(
  (parameter) => !(parameter.in === 'header' && parameter.name === 'X-BoxLite-Referral-Code'),
)
operation.description = [
  operation.description,
  'Pass X-BoxLite-Referral-Code in options.headers for a referred sign-up.',
]
  .filter(Boolean)
  .join('\n\n')

writeFileSync(output, JSON.stringify(spec))
