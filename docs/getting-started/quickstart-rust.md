# Rust quick start

Get up and running with BoxLite Rust crate in 5 minutes.

## Installation

**Local usage reporting is on by default.** Call `boxlite::set_telemetry_enabled(false)`
before creating a runtime to opt out for this process. By default, BoxLite sends random IDs, SDK and version,
OS, architecture, time zone, operation times and results, including exit codes and durations, to
`opensource.telemetry.boxlite.ai` to measure usage and reliability. The receiver can infer country
from the connection IP. Unsent events expire after 24 hours. The proposed receiver retention is
30 days. [Reporting controls and fields](../concepts/telemetry.md).

**Requirements:** Rust 1.88 or later

Add BoxLite to your project:

```bash
cargo add boxlite tokio futures --features tokio/macros,tokio/rt-multi-thread
```

## Basic execution

Create a file `src/main.rs`:

```rust
use boxlite::{BoxliteRuntime, BoxOptions, BoxCommand, RootfsSpec};
use futures::StreamExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Create runtime
    let runtime = BoxliteRuntime::default_runtime();

    // Create box
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        ..Default::default()
    };
    let litebox = runtime.create(options, None).await?;

    // Execute command
    let mut execution = litebox
        .exec(BoxCommand::new("echo").arg("Hello from BoxLite!"))
        .await?;

    // Stream stdout
    let mut stdout = execution.stdout().unwrap();
    while let Some(line) = stdout.next().await {
        println!("{}", line);
    }

    Ok(())
}
```

Run it:
```bash
cargo run
```

## From source (development)

For contributing or local development:

```bash
# Clone repository
git clone https://github.com/boxlite-ai/boxlite.git
cd boxlite

# Initialize submodules (critical!)
git submodule update --init --recursive

# Install platform dependencies
make setup

# Build
cargo build

# Run tests
cargo test
```

See [CONTRIBUTING.md](../../CONTRIBUTING.md) for detailed build instructions.

## Next steps

- **[Concepts](../concepts/README.md)** - Understand how BoxLite works
  - Core components (Runtime, LiteBox, VMM, Portal)
  - Image management and rootfs preparation
  - Host-guest communication protocol
- **[Reference](../reference/README.md#rust-api)** - Rust API reference
