function installedVersion(): string {
  const version = process.env.BOXLITE_CLI_VERSION
  if (!version) throw new Error('BOXLITE_CLI_VERSION is required to run App commands')
  return version
}

export const VERSION = installedVersion()
