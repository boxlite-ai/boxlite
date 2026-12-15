const { mkdirSync, readFileSync, writeFileSync } = require('node:fs')
const { createRequire } = require('node:module')
const { dirname, join, resolve } = require('node:path')

const root = resolve(__dirname, '../..')
const ts = require(join(root, 'sdks/node/node_modules/typescript'))
const lib = join(root, 'apps/dashboard/src/lib')
const output = resolve(process.argv[2])
const rustSdk = resolve(process.argv[3])

function loadTypeScript(filename) {
  const requireFromFile = createRequire(filename)
  const { outputText } = ts.transpileModule(readFileSync(filename, 'utf8'), {
    fileName: filename,
    compilerOptions: { module: ts.ModuleKind.CommonJS, esModuleInterop: true },
  })
  const exports = {}
  // The Dashboard's Vite ?raw imports provide the original template text.
  const requireSource = (specifier) =>
    specifier.endsWith('?raw')
      ? readFileSync(resolve(dirname(filename), specifier.slice(0, -4)), 'utf8')
      : requireFromFile(specifier)
  new Function('require', 'exports', outputText)(requireSource, exports)
  return exports
}

const { getOnboardingInterfaces, renderOnboardingCodeExample } = loadTypeScript(
  join(lib, 'onboarding-code-examples.ts'),
)
const { quickstartRecipeFor } = loadTypeScript(join(lib, 'quickstart/recipes.ts'))
const names = {
  python: 'main.py',
  typescript: 'index.mts',
  go: 'main.go',
  rust: 'main.rs',
  c: 'main.c',
  cli: 'quickstart.sh',
  rest: 'quickstart-rest.sh',
}

mkdirSync(output, { recursive: true })
const interfaces = getOnboardingInterfaces()
for (const { id } of interfaces) {
  if (!names[id]) throw new Error('Add a Cloud E2E runner for Quickstart interface ' + id)
  const example = renderOnboardingCodeExample(id, {
    restApiUrl: 'https://api.dev.boxlite.ai',
    command: quickstartRecipeFor('code-execution').command,
  })
  writeFileSync(join(output, names[id]), example + '\n')
}
writeFileSync(join(output, 'interfaces.json'), JSON.stringify(interfaces.map(({ id }) => id)) + '\n')

const nodeExample = readFileSync(join(output, names.typescript), 'utf8')
const { outputText } = ts.transpileModule(nodeExample, {
  fileName: names.typescript,
  compilerOptions: { module: ts.ModuleKind.NodeNext, target: ts.ScriptTarget.ES2022 },
})
writeFileSync(join(output, 'index.mjs'), outputText)

writeFileSync(
  join(output, 'Cargo.toml'),
  [
    '[workspace]',
    '[package]',
    'name = "quickstart-rust"',
    'version = "0.0.0"',
    'edition = "2021"',
    'publish = false',
    '[[bin]]',
    'name = "quickstart-rust"',
    'path = "main.rs"',
    '[dependencies]',
    `boxlite = { path = ${JSON.stringify(rustSdk)}, default-features = false, features = ["rest"] }`,
    'futures = "0.3"',
    'tokio = { version = "1", features = ["macros", "rt-multi-thread"] }',
  ].join('\n') + '\n',
)
