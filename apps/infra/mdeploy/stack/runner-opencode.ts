/** Standard Linux AMD64 OpenCode build and its immutable release digests. */
export const CLOUD_OPENCODE = {
  url: 'https://github.com/anomalyco/opencode/releases/download/v2.2.2/opencode-linux-x64.tar.gz',
  archiveSha256: '3a38b8c284450a5ca81a2c1ebbf29ebe05e618518f095da0066652167eb0eb33',
  executableSha256: '4452778e23fbda075eb2f83c2574b1d7452af8e347c52b8d9e016838b9c530d9',
}

/** The Runner exports only the resolved current directory, excluding the archive and lock. */
export const RUNNER_OPENCODE_CACHE = '/opt/boxlite/agents/opencode/2.2.2/linux-amd64'

export function openCodeDeployment(artifact = CLOUD_OPENCODE) {
  if (
    !/^https:\/\/[A-Za-z0-9.-]+\/[A-Za-z0-9/_.-]+$/.test(artifact.url) ||
    ![artifact.archiveSha256, artifact.executableSha256].every((digest) => /^[0-9a-f]{64}$/.test(digest))
  ) {
    throw new Error('Runner OpenCode requires an HTTPS asset URL and two lowercase SHA256 digests')
  }
  const setup = `OPENCODE_CACHE='${RUNNER_OPENCODE_CACHE}'

runner_opencode_digest_matches() {
  [ -f "$2" ] && [ ! -L "$2" ] && printf '%s  %s\\n' "$1" "$2" | sha256sum -c - >/dev/null 2>&1
}

runner_opencode_matches() {
  local generation
  generation=$(readlink "$OPENCODE_CACHE/current") || return 1
  [[ "$generation" =~ ^generation\\.[A-Za-z0-9]{8}$ ]] || return 1
  local directory="$OPENCODE_CACHE/$generation"
  [ ! -L "$directory" ] && [ -x "$directory/opencode" ] &&
    runner_opencode_digest_matches '${artifact.executableSha256}' "$directory/opencode"
}

install_runner_opencode() (
  [ "$(uname -m)" = x86_64 ] || { echo 'OpenCode cache requires an AMD64 Runner' >&2; return 1; }
  mkdir -p -m 0755 "$OPENCODE_CACHE" || return 1
  exec 9>"$OPENCODE_CACHE/.lock" || return 1
  flock -w 5 9 || { echo 'OpenCode cache installation already in progress' >&2; return 1; }
  runner_opencode_matches && return 0

  local staging archive generation
  staging=$(mktemp -d "$OPENCODE_CACHE/.staging.XXXXXXXX") || return 1
  trap 'rm -rf -- "$staging"' EXIT
  archive="$OPENCODE_CACHE/archive.tar.gz"
  if ! runner_opencode_digest_matches '${artifact.archiveSha256}' "$archive"; then
    timeout 120 curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \\
      --connect-timeout 10 --max-time 90 --max-filesize 134217728 --retry 2 \\
      '${artifact.url}' -o "$staging/archive.tar.gz" || return 1
    runner_opencode_digest_matches '${artifact.archiveSha256}' "$staging/archive.tar.gz" || {
      echo 'OpenCode release archive SHA256 mismatch' >&2; return 1
    }
    chmod 0444 "$staging/archive.tar.gz" && mv -Tf -- "$staging/archive.tar.gz" "$archive" || return 1
  fi

  mkdir -m 0755 "$staging/release" || return 1
  (ulimit -f 262144 && tar -xOzf "$archive" opencode) > "$staging/release/opencode" || return 1
  runner_opencode_digest_matches '${artifact.executableSha256}' "$staging/release/opencode" || {
    echo 'OpenCode executable SHA256 mismatch' >&2; return 1
  }
  chmod 0555 "$staging/release/opencode" || return 1
  generation="generation.\${staging##*.}"
  mv -T -- "$staging/release" "$OPENCODE_CACHE/$generation" &&
    ln -s "$generation" "$staging/current" &&
    mv -Tf -- "$staging/current" "$OPENCODE_CACHE/current" || return 1
  echo 'Runner OpenCode 2.2.2 verified and published'
)
`
  const install = "install_runner_opencode || echo 'Managed OpenCode is unavailable on this Runner' >&2"
  return {
    setup,
    install: `${setup}\n${install}\n`,
    enforce: `${setup}\nif systemctl is-enabled --quiet boxlite-runner 2>/dev/null ||
    systemctl is-active --quiet boxlite-runner; then
  ${install}
fi
`,
  }
}
