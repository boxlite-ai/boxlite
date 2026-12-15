#!/usr/bin/env node
const fs = require('node:fs')
const [group, resource, action, vmName, ...options] = process.argv.slice(2)
if (
  group !== 'compute' ||
  resource !== 'instances' ||
  action !== 'describe' ||
  !options.includes('--project=project') ||
  !options.includes(vmName.endsWith('-2') ? '--zone=us-east5-c' : '--zone=us-east5-a') ||
  !options.includes('--format=value(id)')
)
  process.exit(2)
fs.appendFileSync(process.env.TEST_GCE_CALLS, vmName + '\n')
const value = JSON.parse(fs.readFileSync(process.env.TEST_GCE_INSTANCES, 'utf8'))[vmName]
if (value === undefined) {
  console.error('synthetic-gcloud-error')
  process.exit(1)
}
process.stdout.write(value + '\n')
