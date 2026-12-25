// Judges a ComputeSDK TTI result. The suite exits 0 and reports a 0 ms median even
// when every box fails, so its exit code and percentiles cannot be trusted alone.
//
//   node report.mjs <latest.json> <expected boxes>
import { appendFileSync, readFileSync } from 'node:fs'

const [file, expectedText] = process.argv.slice(2)
const expected = Number(expectedText)
if (!file || !Number.isInteger(expected) || expected < 1) {
  console.error('usage: node report.mjs <latest.json> <expected boxes>')
  process.exit(2)
}

const problems = []
let result
try {
  result = JSON.parse(readFileSync(file, 'utf8')).results?.find(({ provider }) => provider === 'boxlite')
  if (!result) problems.push('The result file has no BoxLite entry.')
} catch (error) {
  problems.push(`No readable result file: ${error.message}`)
}

const boxes = Array.isArray(result?.iterations) ? result.iterations : []
const times = boxes.filter((box) => !box.error && box.ttiMs > 0).map((box) => box.ttiMs)
if (result && boxes.length !== expected) problems.push(`The result has ${boxes.length} boxes, expected ${expected}.`)
if (times.length < boxes.length) problems.push(`${boxes.length - times.length} boxes failed. See the benchmark step's log.`)

const ms = (value) => (times.length && value > 0 ? `${Math.round(value)} ms` : 'n/a')
const tti = result?.summary?.ttiMs
const sha = process.env.DEPLOYED_SHA
const lines = [
  `### ComputeSDK TTI on ${process.env.STAGE || 'an unnamed stage'}`,
  '',
  '| Measure | Value |',
  '| --- | --- |',
  `| Boxes ready | ${times.length} / ${expected} |`,
  `| Median | ${ms(tti?.median)} |`,
  `| p95 | ${ms(tti?.p95)} |`,
  `| p99 (suite method, 5% trimmed from each end) | ${ms(tti?.p99)} |`,
  `| Slowest (untrimmed) | ${ms(Math.max(...times))} |`,
  `| Deployed commit (from the caller, not verified) | ${sha ? `\`${sha}\`` : 'not given'} |`,
  '',
  ...problems.map((problem) => `- ${problem}`),
]
const report = lines.join('\n') + '\n'
console.log(report)
if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, report)
process.exitCode = problems.length ? 1 : 0
