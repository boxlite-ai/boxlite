# Native ultra certificate bootstrap

The shared Python entry point is `release.engine.certificates(env, verb, directory, ...)`.
Call it with `pathlib.Path` inputs. The CLI handles arguments and redacted output.
Only the offline custodian runs `init`. Normal CI builds need only the five public
files in `trust/` and an independently approved SHA-256 of `trust.pub`.

## 1. Initialize offline

Use OpenSSL 3+ on a trusted host. Choose two new absolute paths outside any Git
checkout, each under an existing operator-owned directory with mode 0700.
Keep the offline path on separate encrypted storage. Supply a private file
(mode 0600, one high-entropy passphrase of 16–256 bytes). Use canonical paths
without symlinks. Do not pass secret contents in command arguments.

```sh
export CP_CERT_PASSPHRASE_FILE="$PRIVATE/passphrase"
cpctrl --env ultra --output json cert init --offline "$OFFLINE/roots" --directory "$PRIVATE/deploy"
cpctrl --env ultra cert verify --directory "$PRIVATE/deploy" --trust-pub-sha256 "$PIN"
```

Set `PIN` from the approved `trust_pub_sha256` in the init receipt and keep it
separate from the deployment files. Equivalent engine calls use
`certificates("ultra", "init", directory, offline=roots, passphrase_file=path)`
and `certificates("ultra", "verify", directory, pin=pin)`. Offline checks
validate the signed inventory, key pairs, names, usages and certificate chains.
The result contains public fingerprints and expiry dates. Never log file
contents, Kubernetes Secret payloads or passphrases.

Retain and back up the encrypted RPC, HTTPS and manifest signing keys offline.
Copy **only** `deploy/trust/` to the native image builder. Set
`CP_RUNNER_TRUST_DIR` to that copy and pin `native.profile.trust_pub_sha256`
in the build specification. Securely transfer the private deployment directory
to the dedicated management host, preserving ownership and permissions.
Keep all private keys out of build inputs, Git, Pulumi state and VM metadata.

## 2. Bootstrap a new management generation

Set `CP_RUNNER_ISSUER` to the string `1` alongside `CP_NATIVE_DISPATCH_PORT`
in the protected management launcher configuration **before** GKE creation.
This opts into an internal load balancer on 8443 with private DNS and a
restricted source range. It leaves administration on the original internal port.
Existing stacks are not automatically modified. Require an attached native
ultra generation and a ready GKE stack with the matching issuer output.

Run on the managed Linux host. Its launcher adds `--managed-ultra`.
The release identity needs permission to get the four named Secrets and
create scoped Secrets in ultra. Do not grant Secret reads to the API account.

```sh
cpctrl cert install --directory "$DEPLOY" --trust-pub-sha256 "$PIN"
cpctrl cert status --directory "$DEPLOY" --trust-pub-sha256 "$PIN"
```

Install first. Neither command contacts the application endpoints. Both
check the generation and the three private Secrets plus the public
`ultra-api-ca` Secret. Only install may create missing entries. It never
edits an existing Secret. Use the shared engine with `pin=pin, ctx=ctx`
inside the authenticated, connected management context for these operations.

Apply the certificate migration and supply normal service settings, including
Autoscaler database and GCE read access. Deploy the API and Autoscaler with
automatic creation disabled. Run the following check before enabling creation.

```sh
cpctrl cert verify --directory "$DEPLOY" --trust-pub-sha256 "$PIN"
```

Managed verification checks the installed Secret bytes and actual API and issuer
HTTPS identities through private DNS, including issuer readiness. A successful
probe covers the reached endpoints. Confirm both replicas and the Runner's
first registration separately. The supplied trust bundle must match the image.

## Recovery and limits

After an interrupted install repeat it with the same verified directory and pin.
A changed receipt or conflicting Secret blocks installation. Repeating init
requires the same offline keys and verifies the result. Recover partial or lost
materials from an approved backup without replacing trust in place. Bootstrap
does not rotate or revoke certificates. Monitor the 90-day service, 365-day
issuer and 30-day Runner lifetimes. Keep automatic host deletion disabled until
retirement and revocation have been verified.
