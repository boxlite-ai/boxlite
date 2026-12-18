import { createHash } from 'node:crypto'
import { gzipSync } from 'node:zlib'
import { RUNNER_ENV_FILE, RUNNER_HOME } from './runner-boot.ts'
import { runnerLogConfig } from './runner-log-config.ts'

const version = '0.144.0'
const sha = '4429eecfb311e35f846af453d46c0a8a72e6773489e8105fb049f5bc9edec022'
const service = 'boxlite-runner-logs'
const binary = `/usr/local/bin/${service}-${version}`
const config = `/etc/boxlite/${service}.yaml`
const unit = `/etc/systemd/system/${service}.service`
const flags = `--config=${config} --feature-gates=+stanza.synchronousLogEmitter`
const definition = `[Unit]
Description=BoxLite runtime and shim log reader
After=network-online.target
RequiresMountsFor=${RUNNER_HOME}

[Service]
EnvironmentFile=${config}.env
Environment=RUNNER_HOME=${RUNNER_HOME}
StateDirectory=${service}
StateDirectoryMode=0700
ExecStart=${binary} ${flags}
Restart=always
RestartSec=10
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
NoNewPrivileges=true
CapabilityBoundingSet=CAP_DAC_READ_SEARCH
UMask=0077

[Install]
WantedBy=multi-user.target
`

const digest = (text: string) => createHash('sha256').update(text).digest('hex')

// Read only these two public settings. Never source Runner credentials into the collector.
const settings = `#!/bin/bash
set -euo pipefail
name=$(sed -n 's/^BOXLITE_RUNNER_NAME=//p' ${RUNNER_ENV_FILE})
endpoint=$(sed -n 's|^OTEL_EXPORTER_OTLP_ENDPOINT=||p' ${RUNNER_ENV_FILE})
[[ "$name" =~ ^[a-zA-Z0-9_.-]+$ && "$endpoint" =~ ^https://[a-zA-Z0-9.-]+$ ]] || exit 1
env_text=$(printf 'RUNNER_NAME=%s\\nOTLP_ENDPOINT=%s' "$name" "$endpoint")
`

export function runnerLogPolicy(enabled: boolean) {
  if (!enabled) return {
    validate: `#!/bin/bash
if systemctl is-enabled --quiet ${service} || systemctl is-active --quiet ${service}; then exit 101; fi
exit 100`,
    enforce: `#!/bin/bash
systemctl disable --now ${service} && exit 100
exit 1`,
  }

  const contents = runnerLogConfig()
  const packed = gzipSync(contents).toString('base64')
  const validate = `${settings}
test -x ${binary} || exit 101
echo '${digest(contents)}  ${config}' | sha256sum --check --status || exit 101
echo '${digest(definition)}  ${unit}' | sha256sum --check --status || exit 101
[[ "$(cat ${config}.env)" == "$env_text" ]] || exit 101
systemctl is-enabled --quiet ${service} || exit 101
systemctl is-active --quiet ${service} || exit 101
exit 100`
  const enforce = `${settings}
umask 077
exec 9>/run/${service}.lock
flock -w 180 9
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
if [[ ! -x ${binary} ]]; then
  curl -fsSL --retry 2 --max-time 90 -o "$work/release.tgz" \
    https://github.com/open-telemetry/opentelemetry-collector-releases/releases/download/v${version}/otelcol-contrib_${version}_linux_amd64.tar.gz
  echo "${sha}  $work/release.tgz" | sha256sum --check --status
  tar -xzf "$work/release.tgz" -C "$work" otelcol-contrib
  install -m 0755 "$work/otelcol-contrib" ${binary}
fi
printf %s '${packed}' | base64 -d | gzip -d > "$work/config.yaml"
RUNNER_NAME="$name" RUNNER_HOME=${RUNNER_HOME} OTLP_ENDPOINT="$endpoint" STATE_DIRECTORY="$work" \
  ${binary} validate --config="$work/config.yaml" --feature-gates=+stanza.synchronousLogEmitter
install -m 0600 "$work/config.yaml" ${config}
printf '%s\\n' "$env_text" > ${config}.env
cat > ${unit} <<'UNIT'
${definition}UNIT
systemctl daemon-reload
systemctl enable ${service}
systemctl restart ${service}
systemctl is-active --quiet ${service}
exit 100`
  return { validate, enforce }
}
