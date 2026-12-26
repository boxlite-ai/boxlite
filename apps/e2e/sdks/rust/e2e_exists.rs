//! Query both identifiers through the public REST SDK, including negative results.
use boxlite::{BoxliteRestOptions, BoxliteRuntime};
use std::{env, error::Error};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let id = args.next().ok_or("missing Box ID")?;
    let name = args.next().ok_or("missing Box name")?;
    let runtime = BoxliteRuntime::rest(
        BoxliteRestOptions::new(env::var("BOXLITE_E2E_URL")?)
            .with_api_key(env::var("BOXLITE_E2E_API_KEY")?)
            .with_path_prefix(env::var("BOXLITE_E2E_PREFIX")?),
    )?;
    let by_id = runtime.exists(&id).await?;
    let by_name = runtime.exists(&name).await?;
    println!("{}", serde_json::json!({"id": by_id, "name": by_name}));
    Ok(())
}
