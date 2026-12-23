use cp_autoscaler::{Result, service};

#[tokio::main]
async fn main() -> Result<()> {
    service::run().await
}
