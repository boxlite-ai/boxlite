/** Host Transparent Huge Page policy shared by boot, AWS SSM, GCP OS Config and legacy SST. */
export const CLOUD_RUNNER_THP = {
  enabled: 'madvise',
  defrag: 'defer',
} as const

/** Default runner process environment enabling libkrun THP (`madvise`). */
export const CLOUD_RUNNER_THP_ENV = {
  KRUN_USE_THP: '1',
} as const

export type RunnerThpPolicy = {
  enabled: 'always' | 'madvise' | 'never'
  defrag: 'always' | 'defer' | 'defer+madvise' | 'madvise' | 'never'
}

const VALID_ENABLED = new Set(['always', 'madvise', 'never'])
const VALID_DEFRAG = new Set(['always', 'defer', 'defer+madvise', 'madvise', 'never'])

/** Shared by first boot, AWS commands and GCP policy enforcement. */
export const thpDeployment = (policy: RunnerThpPolicy = CLOUD_RUNNER_THP) => {
  if (!VALID_ENABLED.has(policy.enabled)) {
    throw new Error(`runner THP enabled policy must be always, madvise, or never (got ${policy.enabled})`)
  }
  if (!VALID_DEFRAG.has(policy.defrag)) {
    throw new Error(
      `runner THP defrag policy must be always, defer, defer+madvise, madvise, or never (got ${policy.defrag})`,
    )
  }

  const setup = `THP_SYSFS_DIR="\${BOXLITE_THP_SYSFS_DIR:-/sys/kernel/mm/transparent_hugepage}"
THP_TMPFILES_PATH="\${BOXLITE_THP_TMPFILES_PATH:-/etc/tmpfiles.d/boxlite-thp.conf}"
THP_ENABLED_PATH="$THP_SYSFS_DIR/enabled"
THP_DEFRAG_PATH="$THP_SYSFS_DIR/defrag"
THP_TMPFILES_CONTENT='w /sys/kernel/mm/transparent_hugepage/enabled - - - - ${policy.enabled}
w /sys/kernel/mm/transparent_hugepage/defrag - - - - ${policy.defrag}'

runner_thp_sysfs_has() {
  [ -r "$1" ] && grep -qF "[$2]" "$1"
}

runner_thp_tmpfiles_matches() {
  [ -f "$THP_TMPFILES_PATH" ] && [ "$(cat "$THP_TMPFILES_PATH" 2>/dev/null)" = "$THP_TMPFILES_CONTENT" ]
}

runner_thp_matches() {
  runner_thp_tmpfiles_matches &&
    runner_thp_sysfs_has "$THP_ENABLED_PATH" '${policy.enabled}' &&
    runner_thp_sysfs_has "$THP_DEFRAG_PATH" '${policy.defrag}'
}

write_runner_thp_tmpfiles() {
  if runner_thp_tmpfiles_matches; then return 0; fi
  local dir next
  dir="$(dirname "$THP_TMPFILES_PATH")"
  mkdir -p "$dir" || return 1
  next="$(mktemp "$dir/.boxlite-thp.XXXXXX")" || return 1
  if printf '%s\\n' "$THP_TMPFILES_CONTENT" > "$next" &&
      chmod 0644 "$next" &&
      mv -f "$next" "$THP_TMPFILES_PATH"; then
    return 0
  fi
  rm -f "$next"
  return 1
}

apply_runner_thp_value() {
  local path="$1" value="$2" content
  [ -e "$path" ] || { echo "FATAL: missing THP sysfs path $path" >&2; return 1; }
  if runner_thp_sysfs_has "$path" "$value"; then return 0; fi
  [ -w "$path" ] || { echo "FATAL: THP sysfs path is not writable: $path" >&2; return 1; }
  printf '%s\\n' "$value" > "$path" || { echo "FATAL: failed writing $value to $path" >&2; return 1; }
  content="$(cat "$path")" || { echo "FATAL: failed reading THP sysfs path $path" >&2; return 1; }
  if printf '%s\\n' "$content" | grep -qF '['; then
    printf '%s\\n' "$content" | grep -qF "[$value]" || {
      echo "FATAL: THP sysfs $path did not select [$value]" >&2
      return 1
    }
  else
    [ "$content" = "$value" ] || {
      echo "FATAL: THP sysfs $path did not store $value" >&2
      return 1
    }
  fi
}

install_runner_thp() {
  write_runner_thp_tmpfiles &&
    apply_runner_thp_value "$THP_ENABLED_PATH" '${policy.enabled}' &&
    apply_runner_thp_value "$THP_DEFRAG_PATH" '${policy.defrag}'
}
`

  const dropinSetup = `THP_UNIT_DROPIN="\${BOXLITE_THP_UNIT_DROPIN_PATH:-/etc/systemd/system/boxlite-runner.service.d/thp.conf}"
THP_UNIT_DROPIN_CONTENT='[Service]
Environment=KRUN_USE_THP=${CLOUD_RUNNER_THP_ENV.KRUN_USE_THP}'

runner_thp_dropin_matches() {
  [ -f "$THP_UNIT_DROPIN" ] && [ "$(cat "$THP_UNIT_DROPIN" 2>/dev/null)" = "$THP_UNIT_DROPIN_CONTENT" ]
}

write_runner_thp_dropin() {
  if runner_thp_dropin_matches; then return 0; fi
  local dir next
  dir="$(dirname "$THP_UNIT_DROPIN")"
  mkdir -p "$dir" || return 1
  next="$(mktemp "$dir/.thp.conf.XXXXXX")" || return 1
  if printf '%s\\n' "$THP_UNIT_DROPIN_CONTENT" > "$next" &&
      chmod 0644 "$next" &&
      mv -f "$next" "$THP_UNIT_DROPIN"; then
    return 0
  fi
  rm -f "$next"
  return 1
}
`

  const enforceBody = `set -euo pipefail
${setup}
# First boot installs its own THP policy before enabling or starting the service.
if ! systemctl is-enabled --quiet boxlite-runner 2>/dev/null &&
    ! systemctl is-active --quiet boxlite-runner; then exit 0; fi
if runner_thp_matches; then echo 'runner THP already current'; exit 0; fi
install_runner_thp
`

  return {
    setup,
    install: `${setup}\ninstall_runner_thp\n`,
    enforce: `(\n${enforceBody})\n`,
    installDropin: `${dropinSetup}\nwrite_runner_thp_dropin\n`,
    enforceDropin: `(\nset -euo pipefail
${dropinSetup}
if ! systemctl is-enabled --quiet boxlite-runner 2>/dev/null &&
    ! systemctl is-active --quiet boxlite-runner; then exit 0; fi
if runner_thp_dropin_matches; then echo 'runner THP drop-in already current'; exit 0; fi
write_runner_thp_dropin && systemctl daemon-reload && systemctl restart boxlite-runner
)\n`,
    policyScripts: {
      validate: `#!/bin/bash
set -euo pipefail
${setup}
if ! systemctl is-enabled --quiet boxlite-runner 2>/dev/null &&
    ! systemctl is-active --quiet boxlite-runner; then exit 100; fi
if runner_thp_matches; then exit 100; fi
echo "runner THP configuration needs updating"
exit 101
`,
      enforce: `#!/bin/bash
set -u
bash <<'BOXLITE_RUNNER_THP'
${enforceBody}BOXLITE_RUNNER_THP
status=$?
if [ "$status" -eq 0 ]; then exit 100; fi
exit 101
`,
    },
  }
}
