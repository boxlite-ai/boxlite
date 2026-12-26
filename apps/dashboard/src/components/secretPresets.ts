/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import type { SecretSpec } from '@/api/secret-types'

export const bearerHeader = { header: 'Authorization', template: 'Bearer {value}' }
const token = { ...bearerHeader, format: 'token' } as const
const basic = { header: 'Authorization', template: 'Basic {value}', format: 'basic' } as const

export interface SecretPreset {
  provider: string
  name: string
  url: string
  /** Fixed destination, or an example only when a host is required. */
  host: string
  hostSuffix?: string
  header: string
  template: string
  service?: string
  format?: 'basic' | 'token' | 'uri'
  instructions?: string
  usernameLabel?: string
}

export const commonPresets: SecretPreset[] = [
  ['OpenAI', 'api.openai.com', 'https://platform.openai.com/api-keys'],
  ['Anthropic', 'api.anthropic.com', 'https://platform.claude.com/settings/keys', 'x-api-key'],
  ['Gemini', 'generativelanguage.googleapis.com', 'https://aistudio.google.com/apikey', 'x-goog-api-key'],
  ['DeepSeek', 'api.deepseek.com', 'https://platform.deepseek.com/api_keys'],
  ['OpenRouter', 'openrouter.ai', 'https://openrouter.ai/settings/keys'],
  ['GitHub', 'api.github.com', 'https://github.com/settings/tokens'],
].map(([provider, host, url, header]) => ({
  provider,
  name: provider.toLowerCase(),
  host,
  url,
  ...(header ? { header, template: '{value}' } : bearerHeader),
}))

const googleToken = 'Paste a scoped OAuth access token. Service account JSON cannot be used here. Tokens expire.'

export const secretPresets: SecretPreset[] = [
  ...commonPresets,
  {
    provider: 'AWS',
    name: 'aws',
    service: 'Bedrock Runtime · us-east-1',
    host: 'bedrock-runtime.us-east-1.amazonaws.com',
    ...token,
    instructions: 'Use a Bedrock API key for us-east-1. AWS access key pairs require request signing.',
    url: 'https://docs.aws.amazon.com/bedrock/latest/userguide/api-keys.html',
  },
  {
    provider: 'Discord',
    name: 'discord',
    host: 'discord.com',
    ...token,
    template: 'Bot {value}',
    instructions: 'Paste your bot token without the Bot prefix.',
    url: 'https://discord.com/developers/applications',
  },
  {
    provider: 'Google Cloud',
    name: 'google-cloud',
    service: 'Cloud Storage',
    host: 'storage.googleapis.com',
    ...token,
    instructions: googleToken,
    url: 'https://docs.cloud.google.com/storage/docs/authentication',
  },
  {
    provider: 'Google Sheets',
    name: 'google-sheets',
    host: 'sheets.googleapis.com',
    ...token,
    instructions: googleToken,
    url: 'https://developers.google.com/workspace/sheets/api/scopes',
  },
  {
    provider: 'Hugging Face',
    name: 'hugging-face',
    host: 'huggingface.co',
    ...token,
    instructions: 'Use a Hub access token with the permissions your Box needs.',
    url: 'https://huggingface.co/settings/tokens',
  },
  {
    provider: 'MongoDB',
    name: 'mongodb',
    service: 'Atlas Administration',
    host: 'cloud.mongodb.com',
    ...token,
    instructions:
      'Use an Atlas Administration API access token. It expires in one hour and cannot query database contents.',
    url: 'https://www.mongodb.com/docs/atlas/configure-api-access/',
  },
  {
    provider: 'MySQL',
    name: 'mysql',
    service: 'PlanetScale HTTP',
    host: 'aws.connect.psdb.cloud',
    hostSuffix: '.connect.psdb.cloud',
    ...basic,
    usernameLabel: 'Username',
    instructions:
      'Use the PlanetScale HTTP driver. Enter your database password as the secret value and the host from your connection settings.',
    url: 'https://github.com/planetscale/database-js',
  },
  {
    provider: 'OpenTelemetry',
    name: 'opentelemetry',
    service: 'OTLP/HTTP collector',
    host: 'otel.example.com',
    hostSuffix: '',
    ...token,
    instructions:
      'Use a bearer token for a trusted HTTPS collector. This host receives the token and could send it back to the Box.',
    url: 'https://opentelemetry.io/docs/specs/otel/protocol/exporter/',
  },
  {
    provider: 'Postgres',
    name: 'postgres',
    service: 'Neon HTTP',
    host: 'api.us-east-2.aws.neon.tech',
    hostSuffix: '.neon.tech',
    header: 'Neon-Connection-String',
    template: '{value}',
    format: 'uri',
    instructions:
      'Paste the Postgres connection URI as the secret value. For the HTTP driver, replace the first label of your database host with api.',
    url: 'https://neon.com/docs/serverless/serverless-driver',
  },
  {
    provider: 'Qdrant Cloud',
    name: 'qdrant',
    service: 'Cluster REST API',
    host: 'cluster.region.aws.cloud.qdrant.io',
    hostSuffix: '.cloud.qdrant.io',
    header: 'api-key',
    template: '{value}',
    format: 'token',
    instructions: 'Use a database API key and the exact cluster hostname. Connect over HTTPS on port 443.',
    url: 'https://qdrant.tech/documentation/cloud/cluster-access/',
  },
  {
    provider: 'Slack',
    name: 'slack',
    host: 'slack.com',
    ...token,
    instructions: 'Use a bot token for the Slack Web API.',
    url: 'https://api.slack.com/apps',
  },
  {
    provider: 'Twilio',
    name: 'twilio',
    host: 'api.twilio.com',
    ...basic,
    usernameLabel: 'API key SID',
    instructions:
      'Enter the API key SID and its matching key secret. BoxLite encodes the pair for HTTP Basic authentication.',
    url: 'https://www.twilio.com/docs/usage/requests-to-twilio',
  },
  {
    provider: 'Weights & Biases',
    name: 'wandb',
    host: 'api.forge.coreweave.com',
    ...basic,
    instructions: 'Use your W&B API key for the Forge endpoint. BoxLite encodes it with the username api.',
    url: 'https://forge.coreweave.com/settings',
  },
]

export type SecretTemplate = SecretPreset | 'custom'

export function validHost(preset: SecretPreset, host: string) {
  if (preset.hostSuffix === undefined) return host === preset.host
  const label = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/
  const labels = host.split('.')
  if (host.length > 253 || labels.length < 2 || !labels.every((part) => label.test(part))) return false
  if (!/^[a-z]+$/.test(labels[labels.length - 1])) return false
  if (preset.format === 'uri' && (!host.startsWith('api.') || labels.length !== 5)) return false
  return host.endsWith(preset.hostSuffix)
}

export function presetSpec(preset: SecretPreset, field: (key: string) => string): SecretSpec | string {
  const host = preset.hostSuffix === undefined ? preset.host : field('host').trim().toLowerCase()
  if (!validHost(preset, host))
    return 'Enter an exact hostname like ' + preset.host + ', without a protocol, path or port.'
  let value = field('value')
  if (preset.format === 'basic') {
    const user = preset.usernameLabel ? field('username') : 'api'
    if (!/^[!-~]+$/.test(user) || user.includes(':') || !/^[ -~]+$/.test(value) || !value.trim())
      return 'Enter valid ASCII credentials. The username cannot contain spaces or a colon.'
    value = btoa(user + ':' + value)
  } else if (preset.format === 'uri') {
    try {
      const url = new URL(value)
      if (
        !['postgres:', 'postgresql:'].includes(url.protocol) ||
        !url.hostname ||
        !url.username ||
        !url.password ||
        /\s/.test(value)
      )
        return 'Enter a Postgres connection URI with a username, password and host.'
      if (url.hostname.toLowerCase().replace(/^[^.]+\./, 'api.') !== host)
        return 'Use the Neon HTTP host for the region and cloud in your connection URI.'
    } catch {
      return 'Enter a Postgres connection URI as the secret value.'
    }
  } else if (preset.format === 'token' && !/^[^\s{}]+$/.test(value)) {
    return 'Enter the token alone, without a prefix, spaces or JSON.'
  }
  return { name: field('name'), value, hosts: [host], headers: { [preset.header]: preset.template } }
}
