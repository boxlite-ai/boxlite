#[tokio::main]
async fn main() -> std::io::Result<()> {
    use tracing_subscriber::{filter::Targets, prelude::*};
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_filter(Targets::new().with_target("cp_api", tracing::Level::INFO)),
        )
        .init();
    cp_api::service::run().await
}
