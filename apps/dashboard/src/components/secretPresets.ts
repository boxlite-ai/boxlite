/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
export const bearerHeader = { header: 'Authorization', template: 'Bearer {value}' }

export const secretPresets = [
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

export type SecretTemplate = (typeof secretPresets)[number] | 'custom'
