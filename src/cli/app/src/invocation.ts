function shellQuote(arg: string): string {
  return /^[A-Za-z0-9_@%+=:,./-]+$/.test(arg) ? arg : `'${arg.replace(/'/g, `'\\''`)}'`
}

export function commandLine(prefix: readonly string[], argv: readonly string[]): string {
  return ['boxlite', ...prefix, 'app', ...argv].map(shellQuote).join(' ')
}
