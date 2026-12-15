import { join } from 'node:path'
import { handoffPrompt } from './console-prompt'

describe('App handoff', () => {
  it.each(['packaged', 'fallback'])('selects the platform and organization in the %s prompt', (source) => {
    const template =
      source === 'packaged' ? join(__dirname, '../agent/prompt-template.md') : join(__dirname, 'absent-template.md')
    const config = {
      agentMdPath: join(__dirname, 'agent.md'),
      promptTemplatePath: template,
      managementUrl: 'https://api.example.test/api/v1/org-a',
      artifactUrl: 'https://artifacts.example.test/1',
    }
    const prompt = handoffPrompt({ config }, 'shop', 'staging')
    expect(prompt).toContain('https://boxlite.ai/agent.applet.md')
    expect(prompt).toContain('boxlite auth login --url https://api.example.test/api')
    expect(prompt).toContain('boxlite auth login --url https://api.example.test/api --method api-key')
    expect(prompt).toContain('export BOXLITE_API_URL=https://api.example.test/api/v1/org-a')
    expect(prompt).toContain('boxlite app init --app shop --env staging')
    expect(prompt).toContain('Use the BoxLite CLI.')
  })
})
