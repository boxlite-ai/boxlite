import type { ResolvedRunnerBinary } from '../stack/runner-binary.ts'
import type { RunCommand } from './upgrade-runners.ts'

const commit = /^[0-9a-f]{40}$/
const digest = /^[0-9a-f]{64}$/

export function releaseSupportsProxy(run: RunCommand, root: string, ref: string, artifact: 'api' | 'runner'): boolean {
  const resolved = run('git', ['-C', root, 'rev-parse', '--verify', '--end-of-options', `${ref}^{commit}`])
  if (!resolved.ok || !commit.test(resolved.stdout) || (commit.test(ref) && resolved.stdout !== ref)) {
    throw new Error(`Cannot verify the selected ${artifact} source commit; use a checkout with its release history`)
  }
  const marker = `apps/${artifact}/proxy-rollout-protocol`
  const tree = run('git', ['-C', root, 'ls-tree', '--full-tree', '--name-only', resolved.stdout, '--', marker])
  if (!tree.ok) throw new Error(`Cannot inspect the selected ${artifact} release contract`)
  if (!tree.stdout) return false
  const version = run('git', ['-C', root, 'show', `${resolved.stdout}:${marker}`])
  if (!version.ok || version.stdout !== 'v1') throw new Error(`Unknown ${artifact} release contract`)
  return true
}

export function verifyRunnerArtifact(run: RunCommand, root: string, binary: ResolvedRunnerBinary) {
  const ref = binary.source === 'build' ? binary.identity.split('+')[1] : `refs/tags/v${binary.version}`
  if (!ref || (binary.source === 'build' && !commit.test(ref))) throw new Error('Invalid Runner build provenance')
  const compatible = releaseSupportsProxy(run, root, ref, 'runner')
  const checksum =
    binary.transport === 'gcs'
      ? run('gcloud', ['storage', 'cat', binary.checksumUrl])
      : run('curl', [
          '--fail',
          '--silent',
          '--show-error',
          '--location',
          '--proto',
          '=https',
          '--proto-redir',
          '=https',
          '--max-time',
          '20',
          binary.checksumUrl,
        ])
  const [sha, name, extra] = checksum.stdout.trim().split(/\s+/)
  if (
    !checksum.ok ||
    !digest.test(sha ?? '') ||
    name?.replace(/^\*/, '') !== binary.tarballName ||
    extra !== undefined
  ) {
    throw new Error('Cannot verify the selected Runner archive checksum')
  }
  return { compatible, binary: { ...binary, digest: sha } }
}

export function verifyGcpReleaseArtifacts({
  run,
  root,
  apiImage,
  runner,
}: {
  run: RunCommand
  root: string
  apiImage: string
  runner: ResolvedRunnerBinary
}) {
  const ref = apiImage.match(/(?:[:-])([a-f0-9]{40})$/)?.[1]
  if (!ref) throw new Error('Cannot verify the selected API image source commit')
  const apiCompatible = releaseSupportsProxy(run, root, ref, 'api')
  const checkedRunner = verifyRunnerArtifact(run, root, runner)
  const image = run('gcloud', [
    'artifacts',
    'docker',
    'images',
    'describe',
    apiImage,
    '--format=value(image_summary.digest)',
  ])
  if (!image.ok || !image.stdout.startsWith('sha256:') || !digest.test(image.stdout.slice(7))) {
    throw new Error('Cannot verify the selected API image digest')
  }
  return {
    legacy: !apiCompatible || !checkedRunner.compatible,
    apiImage: `${apiImage.slice(0, apiImage.lastIndexOf(':'))}@${image.stdout}`,
    runner: checkedRunner.binary,
  }
}
