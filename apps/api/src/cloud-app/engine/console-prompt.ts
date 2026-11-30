/** The App handoff prompt with its organization API URL and project selection. */
import { existsSync, readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import type { Config } from './config'

type PromptContext = { config: Pick<Config, 'promptTemplatePath' | 'agentMdPath' | 'managementUrl' | 'artifactUrl'> }

const FALLBACK_TEMPLATE = `You are building an app on BoxLite Cloud. First read {{AGENT_URL}} and follow it exactly.

export BOXLITE_API_URL={{API_URL}}
App: {{APP}}
Environment: {{ENV}}

Use the BoxLite CLI with Node.js 20.18.1 or newer. If needed, ask the user to sign in with an account that has Apps permissions using boxlite auth login --url {{SERVER_URL}}. To sign in with an organization key, use boxlite auth login --url {{SERVER_URL}} --method api-key and enter the key at the prompt.
In the project directory, run boxlite app init --app {{APP}} --env {{ENV}} with the organization API URL above.

What I want: {{REQUEST}}
`

function promptTemplate(ctx: PromptContext): string {
  const path = ctx.config.promptTemplatePath ?? join(dirname(ctx.config.agentMdPath), 'prompt-template.md')
  return existsSync(path) ? readFileSync(path, 'utf8') : FALLBACK_TEMPLATE
}

export function handoffPrompt(ctx: PromptContext, app: string, env = 'main'): string {
  return (
    promptTemplate(ctx)
      .replaceAll('{{API_URL}}', ctx.config.managementUrl)
      .replaceAll('{{SERVER_URL}}', new URL('..', ctx.config.managementUrl).href.replace(/\/$/, ''))
      .replaceAll('{{AGENT_URL}}', ctx.config.artifactUrl + '/agent.md')
      .replaceAll('{{APP}}', app)
      .replaceAll('{{ENV}}', env)
      .replace(/^.*\{\{REQUEST\}\}.*$/m, 'What I want: (tell your agent here)')
      .trimEnd() + '\n'
  )
}
