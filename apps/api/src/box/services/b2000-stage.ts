// Only the benchmark branch's Stage API. Cloud Run sets K_SERVICE, not the caller.
export const isB2000Stage = () => process.env.K_SERVICE === 'boxlite-app-stage-api'
