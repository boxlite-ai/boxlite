//! Read synthetic object metadata through cp_storage. Only the loopback recorder is reachable.
#![recursion_limit = "512"]
#[path = "support/single_request.rs"]
mod single_request;
use cp_common::error::{Error, Kind};
use cp_http::Client as Http;
use cp_storage::Version;
use hyper::{Method, http::request::Parts};
use single_request::Operation;
const OBJECT: &str = "small.bin";
const BUCKET: &str = "cp-local-probe";
// Synthetic object contains b"123456789".
const VERSION: Version = Version {
    generation: 7,
    crc32c: 0xe3069283,
};
const META: &[u8] = br#"{"generation":"7","crc32c":"4waSgw=="}"#;

struct Metadata(cp_storage::Client);

impl Operation for Metadata {
    const MODE: &'static str = "storage";
    fn new(http: Http, _: usize) -> single_request::Result<Self> {
        Ok(Self(cp_storage::Client::new(http, BUCKET)?))
    }

    fn check(&self, parts: &Parts, bytes: &[u8]) -> Option<&'static [u8]> {
        let valid = parts.method == Method::GET
            && parts.uri.path() == "/storage/v1/b/cp-local-probe/o/small.bin"
            && parts.uri.query() == Some("fields=generation%2Ccrc32c")
            && bytes.is_empty();
        valid.then_some(META)
    }
    async fn send(&self, _: usize) -> Result<(), Error> {
        if self.0.head(OBJECT).await? != VERSION {
            return Err(Error::new(Kind::Permanent, "object metadata mismatch"));
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), Error> {
        self.0.close().await
    }
}

#[tokio::main]
async fn main() -> single_request::Result<()> {
    single_request::run::<Metadata>().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use single_request::{Counts, Finished, offer_length, percentiles, record};
    use std::time::{Duration, Instant};
    #[test]
    fn offering_faster_keeps_the_original_deadline() {
        let window = Duration::from_secs(60);
        assert_eq!(offer_length(window, None).unwrap(), window);
        assert_eq!(
            offer_length(window, Some("59000")).unwrap(),
            Duration::from_secs(59)
        );
        for bad in ["0", "60001", "n/a"] {
            assert!(offer_length(window, Some(bad)).is_err());
        }
    }

    #[test]
    fn window_and_drain_count_every_attempt_once() {
        let start = Instant::now();
        let end = start + Duration::from_secs(1);
        let mut window = Counts::default();
        let mut after = Counts::default();
        let mut latency = Vec::new();
        for (finished, result) in [
            (end, Ok(())),
            (end, Err(Error::new(Kind::Rejected, "busy"))),
            (end + Duration::from_micros(1), Ok(())),
            (
                end + Duration::from_secs(1),
                Err(Error::new(Kind::UnknownWrite, "late")),
            ),
        ] {
            let item = Finished {
                scheduled: start,
                finished,
                result,
            };
            record(item, end, &mut window, &mut after, &mut latency);
        }
        assert_eq!((window.completed, window.rejected), (1, 1));
        assert_eq!((after.completed, after.failed), (1, 1));
        assert_eq!(window.total() + after.total(), 4);
        assert_eq!(
            percentiles(latency),
            json!({"p50":1000000,"p95":1000001,"p99":1000001})
        );
    }
}
