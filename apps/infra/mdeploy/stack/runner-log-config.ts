// Filelog and OTTL operate on the host. Keep provider-specific installation outside this module.
const prefix = String.raw`^(?P<ts>\d{4}-\d\d-\d\dT[\d:.]+Z)\s+(?P<level>TRACE|DEBUG|INFO|WARN|ERROR)\s`

function source(component: 'runtime' | 'shim') {
  const path = component === 'runtime' ? 'logs/boxlite.log' : 'boxes/*/logs/boxlite-shim.log'
  const base = '${env:RUNNER_HOME}/' + path
  return {
    include: [base, base + '.[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]'],
    include_file_path: true,
    include_file_name: false,
    storage: 'file_storage',
    start_at: 'end',
    max_log_size: '1MiB',
    retry_on_failure: { enabled: true, max_elapsed_time: '0s' },
    multiline: { line_start_pattern: prefix },
    resource: { 'service.name': 'boxlite-' + component, 'host.name': '${env:RUNNER_NAME}' },
    attributes: { component },
    operators: [
      ...(component === 'shim' ? [{
        type: 'regex_parser', parse_from: 'attributes["log.file.path"]',
        regex: '/boxes/(?P<runtime_id>[^/]+)/logs/', on_error: 'send_quiet',
      }] : []),
      {
        type: 'regex_parser', regex: prefix, on_error: 'send_quiet',
        timestamp: { parse_from: 'attributes.ts', layout_type: 'gotime', layout: '2006-01-02T15:04:05.999999999Z07:00' },
        severity: { parse_from: 'attributes.level' },
      },
    ],
  }
}

const raw = String.raw
const quote = (value: string) => JSON.stringify(value)
const candidate = 'log.cache["candidate"]'
const mask = (pattern: string, replacement: string) =>
  `replace_pattern(${candidate}, ${quote(pattern)}, ${quote(replacement)})`

// Match the whole producer trailer. Untrusted output can itself contain headings.
const paths = raw`(Debug files:\n• Console:)[^\n]*(\n• Stderr:)[^\n]*`
const tip = raw`(\n\nTip: Run with RUST_LOG=debug or strace to identify the blocked syscall)?`
const output = raw`(\n\nError output:)\n.*?(\n\.\.\. \(see stderr file for full output\))?`
const commands = raw`(\n\nDiagnostic commands:\n• RUST_LOG=debug boxlite run \.\.\.   \(re-run with tracing\)\n• dmesg \| tail -50                 \(kernel messages\)\n• file \$\(which boxlite-guest\)      \(check binary arch\))`
const timeout = raw`(\n\nTip: Run with RUST_LOG=debug for more details)`
const tail = raw`(\n\nConsole tail \(last [0-9]+ bytes\):)\n.*`
const fields = '$$1 [REDACTED]$$2 [REDACTED]'
const errno = raw`(?:\nclone\(CLONE_NEWUSER\) errno: [0-9]+ \([^\n]+\))?`
const cause = raw`\n\nCause: (?:Unknown restriction\.|AppArmor restricts user namespaces \(kernel.apparmor_restrict_unprivileged_userns=1\)\.|Unprivileged user namespaces disabled \(kernel.unprivileged_userns_clone=0\)\.|Max user namespaces set to zero \(user.max_user_namespaces=0\)\.)`

function section(pattern: string, replacement: string) {
  const match = quote('(?s)' + pattern + '\\z')
  return [
    `set(log.cache["matched"], IsMatch(${candidate}, ${match})) where log.cache["bounded"] == nil`,
    `replace_pattern(${candidate}, ${match}, ${quote(replacement)}) where log.cache["matched"] == true and log.cache["bounded"] == nil`,
    'set(log.cache["bounded"], true) where log.cache["matched"] == true',
  ]
}

const statements = [
  `set(${candidate}, log.body)`,
  'set(log.body, "[REDACTED]")',
  'set(log.attributes["mask.fallback"], true)',
  mask(raw`(?im)((?:authorization|cookie):)[^\n]*(?:\n[ \t]+[^\n]*)*`, '$$1 [REDACTED]'),
  mask(raw`(?i)(https?://)[^/\s@]+@`, '$$1[REDACTED]@'),
  ...section(raw`(Shim stderr:).*?(\n\nDebug files:\n• Console:)[^\n]*(\n• Stderr:)[^\n]*` + commands, fields + '$$3 [REDACTED]$$4'),
  ...section(paths + commands, fields + '$$3'),
  ...section(paths + tip + output, fields + '$$3$$4 [REDACTED]$$5'),
  ...section(paths + tip, fields + '$$3'),
  ...section(raw`(Debug files:\n• Console:)[^\n]*` + tail + timeout, fields + '$$3'),
  ...section(raw`(Debug files:\n• Console:)[^\n]*` + timeout, '$$1 [REDACTED]$$2'),
  ...section(raw`(bwrap stderr:).*?(${errno}${cause}[^\n]*(?:\n(?:  |Bundled bwrap |System bwrap |BoxLite generated one at:|Fix|Alternative:|To skip the sandbox |$)[^\n]*|\n)*)`, '$$1 [REDACTED]$$2'),
  mask(raw`(?m)((?:BoxLite generated one at:|sudo apparmor_parser -r) )[^\n]*`, '$$1[REDACTED]'),
  mask(raw`(?is)((?:stderr|console|error output):).*`, '$$1 [REDACTED]') + ' where log.cache["bounded"] == nil',
  `set(log.cache["check"], ${candidate})`,
  'replace_pattern(log.cache["check"], "(?im)(authorization|cookie|console|stderr|error output): \\\\[REDACTED\\\\]$$", "")',
  'replace_pattern(log.cache["check"], "(?i)(https?://)\\\\[REDACTED\\\\]@", "$$1")',
  'replace_pattern(log.cache["check"], "Console tail \\\\(last [0-9]+ bytes\\\\): \\\\[REDACTED\\\\]", "") where log.cache["bounded"] == true',
  'replace_pattern(log.cache["check"], "\\n\\\\.\\\\.\\\\. \\\\(see stderr file for full output\\\\)\\\\z", "") where log.cache["bounded"] == true',
  `set(log.body, ${candidate}) where IsString(log.cache["check"]) and not IsMatch(log.cache["check"], "(?i)authorization|cookie|stderr:|console:|console tail|error output:|https?://[^/\\\\s]*@")`,
  'set(log.attributes["mask.fallback"], false) where log.body != "[REDACTED]"',
]

export function runnerLogConfig() {
  return JSON.stringify({
    extensions: { file_storage: { directory: '${env:STATE_DIRECTORY}', fsync: true } },
    receivers: { 'filelog/runtime': source('runtime'), 'filelog/shim': source('shim') },
    processors: { transform: { log_statements: [
      { context: 'log', error_mode: 'propagate', statements: [
        'keep_keys(resource.attributes, ["service.name", "host.name"])',
        'keep_keys(scope.attributes, [])',
        'keep_keys(log.attributes, ["component", "runtime_id"])',
      ] },
      { context: 'log', error_mode: 'silent', statements },
      // The Go hook emits fields in map order. Only inspect the sanitized shim message.
      { context: 'log', error_mode: 'silent', conditions: [
        `log.attributes["component"] == "shim" and log.severity_text == "INFO" and IsMatch(log.body, ${quote(prefix + raw`gvproxy: gvproxy runtime metrics [^\r\n]+\z`)})`,
      ], statements: ['heap_alloc_mb', 'sys_mb', 'num_gc', 'goroutines', 'cgo_calls'].map(field => {
        const pattern = quote(raw` ${field}=(?P<value>[0-9]+)(?: |\z)`)
        return `set(log.attributes["gvproxy.${field}"], ExtractPatterns(log.body, ${pattern})["value"])`
      }) },
    ] } },
    connectors: { count: { logs: { 'boxlite.mask.fallback': { conditions: ['attributes["mask.fallback"] == true'] } } } },
    exporters: {
      prometheus: { endpoint: '127.0.0.1:9464' },
      otlp_http: {
        endpoint: '${env:OTLP_ENDPOINT}', headers: { 'X-BoxLite-Log-Source': 'internal' },
        sending_queue: { storage: 'file_storage', sizer: 'bytes', queue_size: 256 * 1024 * 1024, block_on_overflow: true, wait_for_result: false },
        retry_on_failure: { enabled: true, initial_interval: '1s', max_interval: '30s', max_elapsed_time: '0s' },
      },
    },
    service: { extensions: ['file_storage'], pipelines: {
      logs: { receivers: ['filelog/runtime', 'filelog/shim'], processors: ['transform'], exporters: ['otlp_http', 'count'] },
      metrics: { receivers: ['count'], exporters: ['prometheus'] },
    } },
  })
}
