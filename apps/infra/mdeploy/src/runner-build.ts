/*
 * `npm run runner:build -- --stage <stage>`
 *
 * Build a Linux AMD64 runner from this checkout and stage it for one commit.
 *
 * CI is the normal path. This is the local escape hatch for tight iteration on
 * the runner itself: Docker builds the same native library and Go binary on any
 * host, stamps the commit into the health route's version, packages the exact
 * object name `stack/runner-binary.ts` resolves in build mode, and uploads it —
 * then prints the deploy that installs it.
 *
 * Three properties are load-bearing and each is enforced rather than assumed:
 *
 *   the checkout is clean, submodules included. A commit-keyed object that
 *   contained uncommitted work would claim to hold bytes that commit does not
 *   produce, and nothing downstream could tell.
 *
 *   the destination is checked before the build, not after. Compiling libkrun
 *   takes minutes; discovering a missing bucket or an expired session at the
 *   end of it wastes all of them.
 *
 *   publication is write-once. Everything downstream treats version+commit as
 *   an identity — the engine's trigger, the health-route comparison, the
 *   "already serving it" skip — and none of them look at content. A second
 *   publication under one key would leave installed hosts on the old bytes
 *   forever while new hosts got the new ones, under one reported identity.
 *   `--if-none-match '*'` makes S3 refuse with a 412 instead, so changed bytes
 *   need a new commit.
 *
 * A fully published commit is the desired end state, so rerunning for the same
 * clean commit is a no-op rather than a 412 — rerunning is normal here. A
 * *partially* published one is reported rather than repaired: a rebuild is not
 * byte-identical (gzip alone stamps an mtime), so writing the missing manifest
 * would describe bytes that are not the ones stored, and every host would then
 * fail its digest check.
 *
 * Either cloud stages it, under one key: `runner/<commit>/<name>` in the
 * stage's own artifacts bucket, which is S3 on AWS and Cloud Storage on GCP.
 * `stack/runner-binary.ts` composes the same key for the deploy, so the object
 * this uploads is the object a host is told to fetch.
 */

import { mkdtempSync, rmSync, statSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { parseInvocation, type Options } from 'mstage/cli'
import { loadConfig } from 'mstage/config'
import { resolveHome } from 'mstage/home'
import { run as mstage } from 'mstage/run'
import { resolveScope } from 'mstage/scope'
import { deployRoot } from './config.ts'
import { spawnWith, type RunCommand } from './upgrade-runners.ts'
import codex from '../runner-codex/codex.json' with { type: 'json' }
import { CODEX_ARTIFACT } from '../stack/runner-codex.ts'
import openCode from '../runner-opencode/opencode.json' with { type: 'json' }
import { OPEN_CODE_ARTIFACT } from '../stack/runner-opencode.ts'
import { guestTools } from '../stack/guest-tools.ts'
import { gcpRunnerArtifactsBucket, readWorkspaceVersion, runnerArtifactsBucket } from '../stack/runner-binary.ts'

export class RunnerBuildError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'RunnerBuildError'
  }
}

const USAGE = [
  'usage: npm run runner:build -- --stage <stage>',
  '       npm run runner:build -- --stage <stage> --check [--tag <commit>]',
  '',
  'Builds a runner from this checkout and stages it for its commit, so a deploy',
  'can install an unreleased change. The checkout must be clean.',
  'All GCP stages also prepare the managed OpenCode and Codex archives.',
  '',
  '--check answers whether that commit is staged already and builds nothing:',
  '`staged=complete|absent` and `address=<prefix>` on stdout, for a caller that',
  'has to decide whether to spend a build. It reaches the same bucket, so an',
  'unreachable one is still a failure rather than an "absent".',
  '',
  '--tag asks about a commit other than this checkout\'s, the way `mbuild verify',
  '--tag` does. A caller that resolved which commit it deploys must pass it, or',
  'the answer is about whatever happens to be checked out. Reading only, so it',
  'is refused without --check: a build stages what it compiled.',
].join('\n')

const COMMIT = /^[0-9a-f]{40}$/

/** The Dockerfile that produces the tarball and its manifest, repository-relative. */
/**
 * Checkout-relative, and joined to the checkout root before docker sees it.
 *
 * Docker resolves a relative `--file` against its client's own directory, which
 * is neither the build context nor the root: `deployRoot` finds the committed file
 * by walking up, so this runs from `apps/infra` or below. Left relative here
 * because that is how the path reads in the tree and in the error below.
 */
const DOCKERFILE = 'apps/runner/packaging/dev-artifact.Dockerfile'

export type BuildInput = {
  argv: string[]
  environment?: NodeJS.ProcessEnv
  cwd?: string
  log?: (line: string) => void
  checkLogin?: typeof mstage
  resolveHomeWith?: typeof resolveHome
  /** Injected so a build is provable without Docker, an account or a bucket. */
  run?: RunCommand
  /** Injected for the same reason: nothing here should have to write to a disk to be tested. */
  makeWorkDirectory?: () => string
  removeWorkDirectory?: (path: string) => void
  fileExists?: (path: string) => boolean
}

/** A command whose failure is the answer, not an exception to swallow. */
const must = (run: RunCommand, file: string, args: string[], what: string): string => {
  const result = run(file, args)
  if (!result.ok) throw new RunnerBuildError(`${what} failed: ${result.stderr || result.stdout || '(no output)'}`)
  return result.stdout
}

/**
 * The checkout this build is of, asked once and used for everything anchored.
 *
 * Not `deployRoot`, which is the directory holding
 * `mstage.config.json` — `apps/infra` — while everything the Dockerfile copies
 * (`Cargo.toml`, `src/`, `sdks/`, `apps/go.work`) is above it. Asked from that
 * directory rather than from the process's cwd so a nested repository below
 * this one cannot answer instead.
 */
const checkoutRoot = ({ configuration, run }: { configuration: string; run: RunCommand }): string =>
  must(run, 'git', ['-C', configuration, 'rev-parse', '--show-toplevel'], 'locating the checkout root')

/**
 * The commit this artifact is keyed to, and the proof it describes that commit.
 *
 * Anchored to the checkout root rather than to the process's directory: run
 * from a nested repository a bare `rev-parse` answers for that one, and this
 * call decides which commit the object claims to hold.
 */
/**
 * The commit and version this checkout describes, asking nothing of its state.
 *
 * `--check` reads only: it stages nothing, so the rules that make a staged
 * object honest about its commit have nothing to protect there, and demanding a
 * clean tree would make "is this already built?" unanswerable from the working
 * copy someone is asking it from.
 */
export const readCheckout = ({ root, run }: { root: string; run: RunCommand }): { ref: string; version: string } => {
  const ref = must(run, 'git', ['-C', root, 'rev-parse', 'HEAD'], 'reading the checkout’s commit')
  if (!COMMIT.test(ref)) throw new RunnerBuildError(`git returned an invalid commit ${JSON.stringify(ref)}`)
  return { ref, version: readWorkspaceVersion({ from: root }) }
}

export const inspectCheckout = ({ root, run }: { root: string; run: RunCommand }): { ref: string; version: string } => {
  const ref = must(run, 'git', ['-C', root, 'rev-parse', 'HEAD'], 'reading the checkout’s commit')
  if (!COMMIT.test(ref)) throw new RunnerBuildError(`git returned an invalid commit ${JSON.stringify(ref)}`)

  const dirty = must(run, 'git', ['-C', root, 'status', '--porcelain', '--untracked-files=all'], 'reading the tree')
  if (dirty) {
    throw new RunnerBuildError(
      'the checkout has uncommitted changes; commit them before staging a commit-keyed runner artifact',
    )
  }
  const submodules = must(run, 'git', ['-C', root, 'submodule', 'status', '--recursive'], 'reading the submodules')
  const lines = submodules.split('\n').filter(Boolean)
  const named = (marked: string[]) => marked.map((line) => line.trim().split(/\s+/)[1]).join(', ')
  const missing = lines.filter((line) => line.startsWith('-'))
  if (missing.length > 0) throw new RunnerBuildError(`these submodules are not initialised: ${named(missing)}`)
  const mismatched = lines.filter((line) => line.startsWith('+') || line.startsWith('U'))
  if (mismatched.length > 0) {
    throw new RunnerBuildError(`these submodules do not match the commit: ${named(mismatched)}`)
  }
  return { ref, version: readWorkspaceVersion({ from: root }) }
}

/**
 * What a listing means, once each cloud has produced one.
 *
 * Shared because the rule is: all of it, none of it, or a refusal. A rebuild is
 * not byte-identical — gzip alone stamps an mtime — so completing a partial
 * publication would store a manifest describing bytes that are not the ones
 * beside it, and every host would then fail its digest check.
 */
const classifyStaged = ({
  staged,
  names,
  prefix,
}: {
  staged: Set<string>
  names: string[]
  prefix: string
}): 'complete' | 'absent' => {
  const present = names.filter((name) => staged.has(`${prefix}/${name}`))
  if (present.length === 0) return 'absent'
  if (present.length === names.length) return 'complete'
  throw new RunnerBuildError(
    `${prefix}/ is partially published (${present.join(', ')} present). A rebuild is not byte-identical, ` +
      `so completing it here would publish a checksum for different bytes. Delete the objects under ${prefix}/ and rerun.`,
  )
}

/** What is under the prefix, as full keys. The two questions below share it. */
const awsListing = ({
  run,
  region,
  bucket,
  prefix,
}: {
  run: RunCommand
  region: string
  bucket: string
  prefix: string
}): Set<string> => {
  const listed = must(
    run,
    'aws',
    // s3:ListBucket, which is also all `head-bucket` needs: proving the bucket
    // and listing it cost one grant here. Cloud Storage prices them apart —
    // `buckets describe` wants `storage.buckets.get`, which no object role
    // carries — which is why only the GCP source is read by listing alone.
    ['s3api', 'list-objects-v2', '--region', region, '--bucket', bucket, '--prefix', `${prefix}/`, '--query', 'Contents[].Key', '--output', 'text'],
    `listing what is staged under ${prefix}/`,
  )
  return new Set(listed.split(/\s+/).filter((key) => key && key !== 'None'))
}

/**
 * The same question on Cloud Storage.
 *
 * `ls` over the prefix rather than a stat per object: one call, and a prefix
 * that holds nothing exits non-zero with `matched no objects`, which is the
 * answer rather than a failure.
 */
const gcpListing = ({
  run,
  bucket,
  prefix,
}: {
  run: RunCommand
  bucket: string
  prefix: string
}): Set<string> => {
  const listed = run('gcloud', ['storage', 'ls', `gs://${bucket}/${prefix}/`])
  if (!listed.ok) {
    if (/matched no objects|not found|404/i.test(`${listed.stderr}${listed.stdout}`)) return new Set()
    throw new RunnerBuildError(`listing what is staged under ${prefix}/ failed: ${listed.stderr || listed.stdout}`)
  }
  return new Set(
    listed.stdout
      .split(/\s+/)
      .filter(Boolean)
      .map((line) => line.replace(`gs://${bucket}/`, '')),
  )
}

/**
 * One cloud's staging bucket, as the three things this command does to it.
 *
 * A shape rather than a branch at each call site: the build in between is
 * identical, and the differences are exactly these three — how the bucket is
 * proved to exist, how it is listed, and what makes a write refuse to overwrite.
 */
export type Destination = {
  /** How the prefix reads in a message and in the line printed at the end. */
  address: string
  /** Proved before the build, because compiling libkrun takes minutes. */
  assertReachable: () => void
  publishedAlready: () => 'complete' | 'absent'
  /**
   * The object names under the prefix, whatever they are.
   *
   * A promotion has no checkout to read a version from — the name carries one —
   * so the source bucket is the authority on what this commit produced.
   */
  staged: () => string[]
  put: (name: string, file: string) => void
  /**
   * The same object, from another stage's bucket, without passing through here.
   *
   * A promotion's whole point: the bytes a stage already serves are the bytes
   * the next one gets. A rebuild would produce different ones under the same
   * version+commit identity — gzip alone stamps an mtime — and everything
   * downstream compares that identity and never the content.
   */
  copyFrom: (sourceAddress: string, name: string) => void
}

export const awsDestination = ({
  run,
  app,
  stage,
  region,
  prefix,
  names,
}: {
  run: RunCommand
  app: string
  stage: string
  region: string
  prefix: string
  names: string[]
}): Destination => {
  const accountId = must(
    run,
    'aws',
    ['sts', 'get-caller-identity', '--query', 'Account', '--output', 'text'],
    'reading the AWS account id',
  )
  if (!/^[0-9]{12}$/.test(accountId)) {
    throw new RunnerBuildError(`could not read the AWS account id (got ${JSON.stringify(accountId)})`)
  }
  const bucket = runnerArtifactsBucket({ app, stage, accountId })
  return {
    address: `s3://${bucket}/${prefix}`,
    assertReachable: () => {
      must(run, 'aws', ['s3api', 'head-bucket', '--region', region, '--bucket', bucket], `finding the bucket ${bucket}`)
    },
    publishedAlready: () => classifyStaged({ staged: awsListing({ run, region, bucket, prefix }), names, prefix }),
    staged: () => [...awsListing({ run, region, bucket, prefix })].map((key) => key.slice(key.lastIndexOf('/') + 1)),
    copyFrom: (sourceAddress, name) => {
      must(
        run,
        'aws',
        ['s3', 'cp', '--region', region, `${sourceAddress}/${name}`, `s3://${bucket}/${prefix}/${name}`],
        `copying ${name} from ${sourceAddress}`,
      )
    },
    put: (name, file) => {
      must(
        run,
        'aws',
        [
          's3api',
          'put-object',
          '--region',
          region,
          '--bucket',
          bucket,
          '--key',
          `${prefix}/${name}`,
          '--body',
          file,
          // Write-once. See this file's own note: a second publication under one
          // identity is the failure nothing downstream could detect.
          '--if-none-match',
          '*',
        ],
        `uploading ${name}`,
      )
    },
  }
}

export const gcpDestination = ({
  run,
  app,
  stage,
  project,
  prefix,
  names,
}: {
  run: RunCommand
  app: string
  stage: string
  project: string
  prefix: string
  names: string[]
}): Destination => {
  const bucket = gcpRunnerArtifactsBucket({ app, stage, project })
  return {
    address: `gs://${bucket}/${prefix}`,
    assertReachable: () => {
      must(run, 'gcloud', ['storage', 'buckets', 'describe', `gs://${bucket}`], `finding the bucket ${bucket}`)
    },
    publishedAlready: () => classifyStaged({ staged: gcpListing({ run, bucket, prefix }), names, prefix }),
    staged: () => [...gcpListing({ run, bucket, prefix })].map((key) => key.slice(key.lastIndexOf('/') + 1)),
    copyFrom: (sourceAddress, name) => {
      must(
        run,
        'gcloud',
        ['storage', 'cp', `${sourceAddress}/${name}`, `gs://${bucket}/${prefix}/${name}`],
        `copying ${name} from ${sourceAddress}`,
      )
    },
    put: (name, file) => {
      must(
        run,
        'gcloud',
        [
          'storage',
          'cp',
          file,
          `gs://${bucket}/${prefix}/${name}`,
          // Generation 0 is "this object does not exist", which is Cloud
          // Storage's spelling of S3's `--if-none-match '*'`: the same
          // write-once rule, refused by the service rather than by a check that
          // could straddle another upload.
          '--if-generation-match=0',
        ],
        `uploading ${name}`,
      )
    },
  }
}

/** The project a GCP stage declares. The bucket name carries it, so it is not optional. */
const projectOf = (scope: { project?: string | null }, stage: string): string => {
  const project = scope.project?.trim()
  if (!project) {
    throw new RunnerBuildError(`stage "${stage}" declares no project, and a Cloud Storage bucket is named after one`)
  }
  return project
}

// The existing workflow runs runner:build for a missing artifact. Include both agents
// in that check so a failed upload is retried even with a cached binary.
const stageManagedAgent = ({
  label, manifest,
  destination,
  checking,
  run,
  log,
  makeWorkDirectory,
  removeWorkDirectory,
}: {
  label: string
  manifest: Pick<typeof openCode, 'version' | 'url' | 'archiveSha256'>
  destination: Destination
  checking: boolean
  run: RunCommand
  log: (line: string) => void
  makeWorkDirectory: () => string
  removeWorkDirectory: (path: string) => void
}): boolean => {
  const cached = destination.publishedAlready() === 'complete'
  if (!cached && checking) return false

  const name = `${manifest.archiveSha256}.tar.gz`
  const work = makeWorkDirectory()
  try {
    const archive = join(work, name)
    if (cached) {
      must(run, 'gcloud', ['storage', 'cp', `${destination.address}/${name}`, archive], `reading staged ${label}`)
    } else {
      must(run, 'timeout', [
        '--kill-after=5s', '300s', 'curl',
        '--fail', '--silent', '--show-error', '--location',
        '--proto', '=https', '--proto-redir', '=https',
        '--connect-timeout', '10', '--max-time', '240', '--max-filesize', label === 'Codex' ? '201326592' : '134217728',
        '--retry', '2', '--output', archive, manifest.url,
      ], `downloading ${label} ${manifest.version}`)
    }
    const sha256 = must(run, 'sha256sum', [archive], `checking the ${label} archive`).split(/\s/, 1)[0]
    if (sha256 !== manifest.archiveSha256) throw new RunnerBuildError(`${label} archive SHA-256 mismatch`)
    if (cached) return true
    destination.put(name, archive)
    log(`Staged verified ${label} ${manifest.version} at ${destination.address}/${name}`)
    return true
  } finally {
    removeWorkDirectory(work)
  }
}

export const stageManagedAgents = ({
  app, stage, project, checking = false, run, log,
  makeWorkDirectory = () => mkdtempSync(join(tmpdir(), 'boxlite-agent-')),
  removeWorkDirectory = path => rmSync(path, { recursive: true, force: true }),
}: {
  app: string
  stage: string
  project: string
  checking?: boolean
  run: RunCommand
  log: (line: string) => void
} & Pick<BuildInput, 'makeWorkDirectory' | 'removeWorkDirectory'>): boolean =>
  [
    { label: 'OpenCode', manifest: openCode, artifact: OPEN_CODE_ARTIFACT },
    { label: 'Codex', manifest: codex, artifact: CODEX_ARTIFACT },
    ...guestTools,
  ].every(({ label, manifest, artifact }) => stageManagedAgent({
    label, manifest,
    destination: gcpDestination({
      run,
      app,
      stage,
      project,
      prefix: artifact.prefix,
      names: [artifact.name],
    }),
    checking,
    run,
    log,
    makeWorkDirectory,
    removeWorkDirectory,
  }))

export const buildRunner = async ({
  argv,
  environment = process.env,
  cwd = process.cwd(),
  log = console.log,
  checkLogin = mstage,
  resolveHomeWith = resolveHome,
  run: injectedRun,
  makeWorkDirectory = () => mkdtempSync(join(tmpdir(), 'boxlite-runner-artifact-')),
  removeWorkDirectory = (path: string) => rmSync(path, { recursive: true, force: true }),
  fileExists = (path: string) => {
    try {
      return statSync(path).isFile()
    } catch {
      return false
    }
  },
}: BuildInput): Promise<number> => {
  if (argv[0] === 'help' || argv[0] === '--help') {
    log(USAGE)
    return 0
  }

  const { options, inner } = parseInvocation(['build', ...argv], environment, {
    flags: ['check'],
    values: ['tag'],
  })
  if (inner) throw new RunnerBuildError(`runner:build takes no inner command.\n${USAGE}`)

  const config = loadConfig({ cwd, environment })
  const scope = resolveScope({ options: options as Options, config, environment })
  const stage = scope.stage as string

  const signedIn = await checkLogin({ argv: ['login', '--stage', stage], environment, cwd, log })
  if (signedIn !== 0) throw new RunnerBuildError('Required sign-ins are missing; run `npm run mstage login -- -f` first')

  const home = await resolveHomeWith({ scope })
  const cloud = home.identity.home
  const { env: credentials } = await home.identity.childEnvironment()
  const run = injectedRun ?? spawnWith({ ...environment, ...credentials })

  const repository = checkoutRoot({ configuration: deployRoot({ cwd, environment }), run })
  const checking = options.check === true
  /*
   * Which commit is being asked about.
   *
   * The checkout's HEAD only by default, and that default is a trap for a
   * caller that resolved a commit of its own: `mdeploy-all`'s plan job checks
   * out the branch tip and deploys the ref its `resolve` job produced, so the
   * two differ whenever main has moved. Asked about HEAD it answered `absent`
   * for a binary the stage was holding and scheduled a build that the build
   * job — which does check out the resolved commit — finished in 69 seconds
   * having staged nothing.
   *
   * The version still comes from this checkout, so a release bump between the
   * two commits reads as `absent`. That is the safe direction: a spurious
   * build stages nothing, while a spurious skip deploys hosts to a binary that
   * is not there.
   */
  const asked = options.tag as string | undefined
  if (asked !== undefined && !checking) {
    throw new RunnerBuildError(`--tag asks about a commit; a build stages the one it compiled.\n${USAGE}`)
  }
  if (asked !== undefined && !COMMIT.test(asked)) {
    throw new RunnerBuildError(`--tag must be a 40-character commit, received ${JSON.stringify(asked)}`)
  }
  const checkout = checking ? readCheckout({ root: repository, run }) : inspectCheckout({ root: repository, run })
  const ref = asked ?? checkout.ref
  const version = checkout.version
  const archive = `boxlite-runner-v${version}-${ref}-linux-amd64.tar.gz`
  const names = [archive, `${archive}.sha256`]
  const identity = `${version}+${ref}`

  /*
   * The destination, resolved and reachable, before anything is compiled.
   *
   * Each cloud's qualifier comes from where the deploy reads it: AWS's account
   * from the session mstage resolved, Google's project from the stage's own
   * declaration — the same values `sst.config.ts` and `pulumi/program.ts` name
   * the bucket from. A build that staged into one and a deploy that read
   * another would 404 on the host, when a host boots with that staged reference.
   */
  const prefix = `runner/${ref}`
  const destination =
    cloud === 'aws'
      ? awsDestination({ run, app: config.app, stage, region: scope.region as string, prefix, names })
      : gcpDestination({ run, app: config.app, stage, project: projectOf(scope, stage), prefix, names })
  destination.assertReachable()

  /*
   * The whole of `--check`: the same question the skip below asks, answered
   * without the build behind it. Two lines rather than an exit code, because a
   * caller deciding between "nothing to do" and "spend a build" wants the
   * address too, and a partial publication still throws from here — it is not a
   * state anything downstream can act on.
   */
  const binaryStaged = destination.publishedAlready()
  const agentsStaged = cloud !== 'gcp' || stageManagedAgents({
    app: config.app, stage, project: projectOf(scope, stage), checking, run, log, makeWorkDirectory, removeWorkDirectory,
  })
  if (checking) {
    log(`staged=${agentsStaged ? binaryStaged : 'absent'}`)
    log(`address=${destination.address}`)
    return 0
  }

  if (binaryStaged === 'complete') {
    log(`${destination.address}/ is already published; leaving it untouched`)
    log(`RUNNER_ARTIFACT_SOURCE=build RUNNER_ARTIFACT_REF=${ref} npm run mdeploy -- --stage ${stage}`)
    return 0
  }

  const work = makeWorkDirectory()
  try {
    log(`==> building ${identity} for linux/amd64`)
    must(
      run,
      'docker',
      [
        'build',
        '--platform',
        'linux/amd64',
        '--file',
        join(repository, DOCKERFILE),
        '--target',
        'artifact',
        '--build-arg',
        `BUILD_REF=${ref}`,
        '--build-arg',
        `VERSION=${version}`,
        '--build-arg',
        `VERSION_IDENTITY=${identity}`,
        '--output',
        `type=local,dest=${work}`,
        repository,
      ],
      'the runner artifact build',
    )
    for (const name of names) {
      if (!fileExists(join(work, name))) {
        throw new RunnerBuildError(`the build produced no ${name}; ${DOCKERFILE} and this command disagree`)
      }
    }

    for (const name of names) {
      log(`==> uploading ${name}`)
      destination.put(name, join(work, name))
    }
  } finally {
    removeWorkDirectory(work)
  }

  log(`staged ${archive} (${identity}) at ${destination.address}/`)
  /*
   * The runner's own keys, not the global pair.
   *
   * This staged a runner and nothing else, so the API keeps resolving the image
   * for the deployed commit. The global key would point it at a commit image
   * only CI publishes.
   */
  log(`RUNNER_ARTIFACT_SOURCE=build RUNNER_ARTIFACT_REF=${ref} npm run mdeploy -- --stage ${stage}`)
  return 0
}
