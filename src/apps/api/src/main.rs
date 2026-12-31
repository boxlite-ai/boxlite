mod pool_wait;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    use tracing_subscriber::{filter::Targets, prelude::*};
    let waits = (std::env::var("CP_ENV").as_deref() == Ok("ultra")).then(pool_wait::Waits::default);
    tracing_subscriber::registry()
        .with(waits.clone().map(pool_wait::Waits::layer))
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_filter(Targets::new().with_target("cp_api", tracing::Level::INFO)),
        )
        .init();
    if let Some(waits) = waits {
        tokio::spawn(waits.report());
    }
    cp_api::service::run().await
}
