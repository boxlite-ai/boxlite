// Only the benchmark branch's Stage stack. Cloud Run sets K_SERVICE, not the
// caller: the HTTP service is boxlite-app-stage-api and the worker running the
// billing crons is boxlite-app-stage-app-worker. The gates must hold in both,
// so match the whole stage prefix; other stacks (boxlite-app-dev-*) stay out.
export const isB2000Stage = () =>
  process.env.K_SERVICE?.startsWith('boxlite-app-stage-') === true
