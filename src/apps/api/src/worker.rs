pub(crate) mod commerce;
pub(crate) mod reconcile;

use tokio::runtime::{Builder, Handle, Runtime};

/// Owned by the API replica, outside the tasks it runs. Both runtimes use
/// the same Core and the same outbound connection pools.
pub(crate) struct Background {
    pub handle: Handle,
    runtime: Option<Runtime>,
}

impl Background {
    pub fn new() -> std::io::Result<Self> {
        let workers = Handle::current().metrics().num_workers();
        let runtime = Builder::new_multi_thread()
            .worker_threads(workers)
            .thread_name("api-background")
            .enable_all()
            .build()?;
        tracing::info!(workers, "API background workers ready");
        Ok(Self {
            handle: runtime.handle().clone(),
            runtime: Some(runtime),
        })
    }

    #[cfg(test)]
    pub fn with_test_clock() -> Self {
        Self {
            handle: Handle::current(),
            runtime: None,
        }
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        // Boxes::shutdown drains the tracked work. Last clones can also be
        // dropped from a Tokio task, where blocking Runtime::drop would panic.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_has_its_own_workers_and_matches_the_request_runtime() {
        let foreground = Handle::current();
        let background = Background::new().unwrap();
        let (id, workers) = background
            .handle
            .spawn(async {
                let runtime = Handle::current();
                (runtime.id(), runtime.metrics().num_workers())
            })
            .await
            .unwrap();
        assert_ne!(id, foreground.id());
        assert_eq!(workers, foreground.metrics().num_workers());
    }
}
