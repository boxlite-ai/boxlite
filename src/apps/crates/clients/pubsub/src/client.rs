use cp_common::error::{Error, Kind};
use cp_http::Client as Http;
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub struct Batch {
    pub max_messages: usize,
    pub max_bytes: usize,
    pub max_wait: Duration,
}

impl Default for Batch {
    fn default() -> Self {
        Self {
            max_messages: 100,
            max_bytes: 1024 * 1024,
            max_wait: Duration::from_millis(10),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Client {
    pub(super) http: Http,
    pub(super) project: String,
    pub(super) batch: Batch,
}

pub(super) fn invalid() -> Error {
    Error::new(Kind::Permanent, "invalid Pub/Sub resource or batch")
}

pub(super) fn resource(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 255
        || !name.starts_with(|c: char| c.is_ascii_alphabetic())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.~+%".contains(&b))
    {
        return Err(invalid());
    }
    Ok(())
}

impl Client {
    pub fn new(http: Http, project: &str, batch: Batch) -> Result<Self, Error> {
        resource(project)?;
        if !(1..=1000).contains(&batch.max_messages)
            || !(1..=10_000_000).contains(&batch.max_bytes)
            || batch.max_wait.is_zero()
        {
            return Err(invalid());
        }
        Ok(Self {
            http,
            project: project.into(),
            batch,
        })
    }

    pub async fn close(&self) -> Result<(), Error> {
        self.http.close().await
    }
}
