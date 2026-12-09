import openCode from '../runner-image/opencode.json' with { type: 'json' }

export const RUNNER_OPENCODE = `/opt/boxlite/agents/opencode/${openCode.version}/${openCode.platform}/opencode`

/** Optional image content is checked locally. Runner startup can proceed without it. */
export const checkRunnerOpenCode = `if [ ! -f '${RUNNER_OPENCODE}' ] || [ -L '${RUNNER_OPENCODE}' ] ||
   [ ! -x '${RUNNER_OPENCODE}' ] ||
   ! printf '%s  %s\\n' '${openCode.executableSha256}' '${RUNNER_OPENCODE}' | sha256sum -c --status; then
  echo 'Managed OpenCode ${openCode.version} is unavailable on this Runner' >&2
fi
`
