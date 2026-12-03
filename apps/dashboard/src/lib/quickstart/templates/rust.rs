use boxlite::{BoxCommand, BoxOptions, BoxliteRestOptions, BoxliteRuntime, NetworkSpec, RootfsSpec, TunnelOptions};
use futures::StreamExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let api_url = std::env::var("BOXLITE_REST_URL").unwrap_or_else(|_| "{{REST_API_URL}}".to_owned());
    let rt = BoxliteRuntime::rest(BoxliteRestOptions::new(api_url).with_api_key({{API_KEY_RS}}))?;
    let options = BoxOptions {
    rootfs: RootfsSpec::Image("ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0".into()),
    inbound_network: NetworkSpec::default(),
    ..Default::default()
    };
    let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis();
    let name = std::env::var("BOXLITE_BOX_NAME").unwrap_or_else(|_| format!("sdk-quickstart-rust-{suffix}"));
    let box_handle = rt.create(options, Some(name)).await?;
    println!("Created Box: {}", box_handle.id());
    box_handle.start().await?;
{{STEP_EXECUTION}}
    let mut exec = box_handle.exec(BoxCommand::new({{COMMAND_LITERAL}}){{RUST_ARGUMENTS}}).await?;
    let mut stdout = exec.stdout().ok_or("Missing stdout stream")?;
    while let Some(line) = stdout.next().await { print!("{line}"); }
    let result = exec.wait().await?;
    if result.exit_code != 0 { return Err(format!("Command exited with {}", result.exit_code).into()); }
{{STEP_PREVIEW}}
    let server_code = {{SERVER_RS}};
    let server = box_handle.exec(BoxCommand::new("sh").args([
        "-c", r#"nohup python3 -u -c "$1" >/tmp/preview.log 2>&1 </dev/null &"#, "sh", server_code,
    ])).await?;
    if server.wait().await?.exit_code != 0 { return Err("Could not start the preview server".into()); }
    let target = format!("{}:3000", boxlite::net::constants::GUEST_IP).parse()?;
    let preview = box_handle.network().tunnel(target, TunnelOptions::default()).await?;
    let url = preview.uri().ok_or("Cloud did not return a preview URL")?;
    println!("Preview URL: {url}");
    Ok(())
}
