# API and SDK style guide

Use this guide for new or changed public interfaces in the Rust runtime, Python, Node, Go,
C, CLI, REST API, and environment variables. It supplements the
[Rust style guide](rust-style.md); language idiom guides govern details not decided here.
Existing APIs have known drift, listed below, that must not be copied into new interfaces.

## Principles

- Follow each language's idioms while keeping one conceptual name root across surfaces.
  For example, Rust `working_dir`, Python `cwd`, Node `workingDir`, Go `WithWorkDir`, and C
  `workdir` represent the same idea.
- Put validation and runtime behavior in Rust. Wrappers translate values and errors rather
  than reimplementing the runtime.
- Preserve compatibility. Do not add required fields to existing options, change defaults,
  or remove an exported symbol without approval and a deprecation path.
- Name a quantity with its unit when the type does not carry one: `timeout_secs`,
  `memory_mib`; Go and Rust may use duration types instead.

## Options and calls

| Surface | Existing shape | New or changed API rule |
| --- | --- | --- |
| Rust | [`BoxOptions`](../../../src/boxlite/src/runtime/options.rs) with `Default` | Use fields for options and enums for mutually exclusive choices. |
| Python | [keyword options](../../../sdks/python/src/box_handle.rs) | Prefer keyword arguments; retain the async API and its synchronous wrapper. |
| Node | [object options](../../../sdks/node/lib/options.ts) | Use object literals and camelCase; keep Promise-based calls. |
| Go | [functional options and per-call structs](../../../sdks/go/options.go) | Use `With*` constructors for construction options and `context.Context` first on blocking calls. |
| C | [opaque handles and setters](../../../sdks/c/include/boxlite.h) | Keep the C ABI stable, use prefixed names, and document ownership and callback draining. |
| CLI | `boxlite` commands and flags | Use kebab-case flags and stable machine-readable output. |

Represent image/rootfs/checkpoint alternatives as one enum or tagged type instead of
several independently optional fields. A new required option is a breaking change.

## Errors

A new [`BoxliteError`](../../../src/shared/src/errors.rs) variant requires the HTTP mapping
and every SDK error map to be updated. SDKs expose the stable snake_case error code; never
recover a code by matching an error-message prefix. See the
[Node error translation](../../../sdks/node/lib/errors.ts) for the current pattern.

## REST and environment variables

- REST JSON uses snake_case field names, plural resource nouns, resource subpaths, opaque
  IDs and page tokens, the shared error model, and `Idempotency-Key` where applicable.
  Changes to [`box.openapi.yaml`](../../../openapi/box.openapi.yaml) must pass the API
  compatibility check.
- User-facing environment variables use `BOXLITE_<NOUN>`; subsystem prefixes are reserved
  for subsystem-specific settings.
- Explicit code configuration overrides environment configuration, as in
  [`BoxliteRestOptions::from_env`](../../../src/boxlite/src/rest/options.rs) followed by
  `with_*` setters.

## Parity and review

A public change lists every affected surface: Rust, Python, Node, Go, C header, CLI, REST,
and environment variables. Deprecate before removal and call out defaults, error codes,
required fields, and generated OpenAPI changes in the pull request.

### Known gaps

These existing names and shapes are compatibility constraints, not templates for new APIs:

- the five working-directory spellings above;
- separate rootfs, image, and checkpoint options instead of one tagged choice in some SDKs;
- different grouped error-code counts between native and HTTP/SDK surfaces;
- prefix-based Node error recovery;
- legacy `boxId`, `isPublic`, and `storageBackend` REST fields.

## Pre-submit checklist

1. Names follow local casing and unit conventions.
2. Mutually exclusive options cannot be supplied together.
3. Existing inputs and defaults remain valid.
4. Error variants and generated contracts are synchronized.
5. Every SDK and documentation surface is accounted for.
