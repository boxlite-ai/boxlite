/*
 * The execution environment every Cloud Run revision here declares, and why it
 * is said at all.
 *
 * The second generation gives the container a full Linux interface rather than
 * the first generation's intercepted syscalls. A stage had it applied by hand —
 * `gcloud run services update --execution-environment=gen2` — but that writes
 * revision state Pulumi's own does not hold, so the next apply replaced the
 * revision with gen1 again. Declaring the field at every service is what makes
 * the runtime survive deploys instead of drifting back, and the constant is
 * what keeps the four providers from spelling it four ways.
 *
 * Left unset, Cloud Run defaults a revision to the first generation, which is
 * the value the next apply would restore. The field takes the API's own
 * spelling, `EXECUTION_ENVIRONMENT_GEN2` — `gen2` is the gcloud flag's
 * shorthand for the same value.
 */
export const CLOUDRUN_EXECUTION_ENVIRONMENT = 'EXECUTION_ENVIRONMENT_GEN2'

