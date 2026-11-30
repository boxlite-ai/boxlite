export type CliMode = 'standalone' | 'unified'

export function commandName(mode: CliMode = 'standalone'): string {
  return mode === 'unified' ? 'boxlite app' : 'boxlite-app'
}

/** Adapt command examples in CLI-owned prose. API responses and user data keep their original bytes. */
export function commandText(text: string, mode: CliMode = 'standalone'): string {
  if (mode === 'standalone') return text
  return text.replace(/(?<![\w/.-])boxlite-app(?: app\b)?(?![\w/.-])/g, 'boxlite app')
}

/** Render only the literal portions of a hint, preserving names, paths and server messages. */
export function commandExamples(mode: CliMode = 'standalone') {
  return (text: string | TemplateStringsArray, ...values: unknown[]): string => {
    if (typeof text === 'string') return commandText(text, mode)
    return text.reduce((result, part, i) => result + (i ? String(values[i - 1]) : '') + commandText(part, mode), '')
  }
}

function shellQuote(arg: string): string {
  return /^[A-Za-z0-9_@%+=:,./-]+$/.test(arg) ? arg : `'${arg.replace(/'/g, `'\\''`)}'`
}

export function commandLine(mode: CliMode | undefined, prefix: readonly string[], argv: readonly string[]): string {
  const executable = mode === 'unified' ? ['boxlite', ...prefix, 'app'] : ['boxlite-app']
  return [...executable, ...argv].map(shellQuote).join(' ')
}
