import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { parseBase, type Cloud } from 'mstage/config'
import { apiEnvironmentFrom } from '../src/api-environment.ts'
import type { GroupDeclaration } from '../src/env.ts'

const path = new URL('../../mstage.env.json', import.meta.url)
const config = parseBase(path.pathname, readFileSync(path, 'utf8'))
const declaration: GroupDeclaration = {
  groups: config.envSelectGroup,
  optional: config.envOptional,
  where: path.pathname,
}
const references = {
  aws: 'arn:aws:secretsmanager:ap-southeast-1:123456789012:secret:boxlite-dev-turnstile-AbCdEf',
  gcp: 'projects/boxlite-dev/secrets/turnstile/versions/3',
}
const turnstile = {
  TURNSTILE_SITEKEY: 'public-sitekey',
  TURNSTILE_EXPECTED_HOSTNAMES: 'app.example.com',
}
const settings = {
  TURNSTILE_TIMEOUT_MS: '7000',
}
const fixture = (home: Cloud): Record<string, string> => ({
  ...Object.fromEntries(
    (config.envSelectGroup.api ?? [])
      .filter((key) => !config.envOptional.api?.includes(key))
      .map((key) => [key, 'fixture']),
  ),
  STACK_DOMAIN: 'example.com',
  OIDC_ISSUER_BASE_URL: 'https://auth.example.com',
  ...Object.fromEntries(
    ['CLOUD_APP_SESSION_SECRET', 'CLOUD_APP_IDENTITY_PRIVATE_KEY'].map((key) => [
      key,
      JSON.stringify({
        address: home === 'gcp'
          ? `projects/boxlite-dev/secrets/${key}/versions/1`
          : `arn:aws:secretsmanager:ap-southeast-1:123456789012:secret:${key}-AbCdEf`,
      }),
    ]),
  ),
  ...turnstile,
  TURNSTILE_SECRET_KEY: JSON.stringify({ address: references[home] }),
})
const assemble = (home: Cloud, environment: Record<string, string | undefined>) =>
  apiEnvironmentFrom({ environment, declaration, region: 'ap-southeast-1', stage: 'dev', home })

for (const home of ['aws', 'gcp'] as const) {
  test(`${home}: Turnstile configuration reaches the API through separate value and secret channels`, () => {
    const { environment, secrets } = assemble(home, { ...fixture(home), ...settings })
    for (const [key, value] of Object.entries({ ...turnstile, ...settings })) {
      assert.equal(environment[key], value, key)
      assert.equal(secrets[key], undefined, key)
    }
    assert.equal(secrets.TURNSTILE_SECRET_KEY, references[home])
    assert.equal(environment.TURNSTILE_SECRET_KEY, undefined)
    for (const key of ['CLOUD_APP_SESSION_SECRET', 'CLOUD_APP_IDENTITY_PRIVATE_KEY']) {
      assert.equal(secrets[key], JSON.parse(fixture(home)[key]!).address)
      assert.equal(environment[key], undefined)
    }
  })

  test(`${home}: optional registration settings leave defaults to the API and an absent sitekey disables delivery`, () => {
    const { environment } = assemble(home, fixture(home))
    for (const key of Object.keys(settings)) assert.equal(environment[key], undefined, key)
    for (const sitekey of [undefined, '', '  ']) {
      const disabled = assemble(home, {
        ...fixture(home),
        ...settings,
        TURNSTILE_SITEKEY: sitekey,
        TURNSTILE_SECRET_KEY: 'unused-credential',
      })
      assert.equal(
        Object.keys(disabled.environment).some((key) => key.startsWith('TURNSTILE_')),
        false,
      )
      assert.equal(disabled.secrets.TURNSTILE_SECRET_KEY, undefined)
    }
  })

  test(`${home}: missing Turnstile credentials or hostnames stop the deployment`, () => {
    for (const key of ['TURNSTILE_EXPECTED_HOSTNAMES', 'TURNSTILE_SECRET_KEY']) {
      const environment = fixture(home)
      delete environment[key]
      assert.throws(() => assemble(home, environment), new RegExp(`${key} is required when TURNSTILE_SITEKEY is set`))
    }
  })

  test(`${home}: the HubSpot token reaches the API only as a secret reference, and is optional`, () => {
    const HUBSPOT_ACCESS_TOKEN = JSON.stringify({ address: references[home] })
    const held = assemble(home, { ...fixture(home), HUBSPOT_PORTAL_ID: '1', HUBSPOT_ACCESS_TOKEN })
    assert.equal(held.secrets.HUBSPOT_ACCESS_TOKEN, references[home])
    assert.equal(held.environment.HUBSPOT_ACCESS_TOKEN, undefined)
    assert.equal(held.environment.HUBSPOT_PORTAL_ID, '1')
    assert.equal(assemble(home, fixture(home)).secrets.HUBSPOT_ACCESS_TOKEN, undefined)
    assert.throws(
      () => assemble(home, { ...fixture(home), HUBSPOT_ACCESS_TOKEN: 'plaintext-credential' }),
      (error: Error) => /HUBSPOT_ACCESS_TOKEN/.test(error.message) && !error.message.includes('plaintext-credential'),
    )
  })

  test(`${home}: agent accounts get their key as a secret reference and their addresses from the API host`, () => {
    const AGENT_ACCOUNT_ENCRYPTION_KEYS = JSON.stringify({ address: references[home] })
    const relay = 'https://api.example.com/api/agent-model/v1'
    const withKeys = assemble(home, {
      ...fixture(home),
      AGENT_ACCOUNT_ENCRYPTION_KEYS,
      AGENT_ACCOUNT_TYPES: 'grok,bedrock',
      AGENT_ACCOUNT_PAIRS: 'claude:bedrock',
    })
    assert.equal(withKeys.secrets.AGENT_ACCOUNT_ENCRYPTION_KEYS, references[home])
    assert.equal(withKeys.environment.AGENT_ACCOUNT_ENCRYPTION_KEYS, undefined)
    assert.equal(withKeys.environment.AGENT_MODEL_URL, relay)
    assert.equal(withKeys.environment.AGENT_ACCOUNT_TYPES, 'grok,bedrock')
    assert.equal(withKeys.environment.AGENT_ACCOUNT_PAIRS, 'claude:bedrock')
    assert.equal(withKeys.environment.OPENAI_SIGN_IN_REDIRECT_URI, undefined)

    const withSignIn = assemble(home, {
      ...fixture(home),
      AGENT_ACCOUNT_ENCRYPTION_KEYS,
      OPENAI_SIGN_IN_CLIENT_ID: 'approved-client',
      OPENAI_DEVICE_SIGN_IN: 'true',
    })
    assert.equal(withSignIn.environment.OPENAI_SIGN_IN_CLIENT_ID, 'approved-client')
    assert.equal(withSignIn.environment.OPENAI_DEVICE_SIGN_IN, 'true')
    assert.equal(
      withSignIn.environment.OPENAI_SIGN_IN_REDIRECT_URI,
      'https://api.example.com/api/agent-accounts/chatgpt/callback',
    )
    assert.throws(
      () => assemble(home, { ...fixture(home), AGENT_ACCOUNT_ENCRYPTION_KEYS: 'plaintext-key' }),
      (error: Error) =>
        /AGENT_ACCOUNT_ENCRYPTION_KEYS/.test(error.message) && !error.message.includes('plaintext-key'),
    )
  })

  test(`${home}: a stage without agent settings gets none of them`, () => {
    for (const change of [{}, { OPENAI_SIGN_IN_CLIENT_ID: ' ' }]) {
      const { environment, secrets } = assemble(home, { ...fixture(home), ...change })
      for (const key of ['AGENT_MODEL_URL', 'OPENAI_SIGN_IN_REDIRECT_URI', 'AGENT_ACCOUNT_ENCRYPTION_KEYS']) {
        assert.equal(environment[key], undefined, key)
        assert.equal(secrets[key], undefined, key)
      }
    }
    assert.throws(
      () => assemble(home, { ...fixture(home), AGENT_ACCOUNT_ENCRYPTION_KEYS: ' ' }),
      /AGENT_ACCOUNT_ENCRYPTION_KEYS/,
    )
  })

  test(`${home}: Turnstile secret must be a reference for the selected cloud`, () => {
    for (const value of ['plaintext-credential', JSON.stringify({ address: references[home === 'aws' ? 'gcp' : 'aws'] })]) {
      assert.throws(
        () => assemble(home, { ...fixture(home), TURNSTILE_SECRET_KEY: value }),
        (error: Error) => {
          assert.match(error.message, /TURNSTILE_SECRET_KEY/)
          assert.ok(!error.message.includes(value))
          return true
        },
      )
    }
  })
}
