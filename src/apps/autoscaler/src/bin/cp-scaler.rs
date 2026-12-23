#[tokio::main]
async fn main() -> cp_autoscaler::Result<()> {
    cp_autoscaler::admin::cli::run().await
}
