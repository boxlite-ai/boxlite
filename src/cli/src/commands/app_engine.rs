use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

use anyhow::{Context, Result};
use flate2::read::GzDecoder;

use crate::cli::GlobalFlags;

const ENGINE: &[u8] = include_bytes!("../../assets/app-engine.cjs.gz");

pub(crate) fn set_target_prefix(command: &mut Command, global: &GlobalFlags) {
    let mut prefix = Vec::new();
    if let Some(home) = &global.home {
        prefix.extend(["--home".to_owned(), home.display().to_string()]);
    }
    if let Some(url) = &global.url {
        prefix.extend(["--url".to_owned(), url.clone()]);
    } else if let Some(name) = &global.profile {
        prefix.extend(["--context".to_owned(), name.clone()]);
    }
    if let Some(path) = &global.path_prefix {
        prefix.extend(["--path-prefix".to_owned(), path.clone()]);
    }
    command.env(
        "BOXLITE_APP_CLI_PREFIX",
        serde_json::json!(prefix).to_string(),
    );
}

/// Replace the CLI process so Node owns its terminal, signals and exit status.
pub fn exec(mut command: Command, argv: &[OsString]) -> Result<i32> {
    let mut script = tempfile::Builder::new()
        .prefix("boxlite-hosted-")
        .suffix(".cjs")
        .tempfile()
        .context("create temporary App command engine")?;
    io::copy(&mut GzDecoder::new(ENGINE), &mut script).context("unpack App command engine")?;

    // CommonJS loads the entire bundle synchronously. Node can unlink it as
    // soon as require returns, including while an async command is still running.
    let loader = "const path = process.argv[1]; try { require(path) } finally { require('node:fs').unlinkSync(path) }";
    let error = command
        .args(["--input-type=commonjs", "-e", loader, "--"])
        .arg(script.path())
        .args(argv)
        .exec();
    Err(error).context("start Node.js for boxlite app (requires Node.js 20.18.1 or newer on PATH)")
}
