//! Google Cloud Storage JSON API. A returned version is immutable.
//! Callers publish staged downloads only after successful verification.
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use cp_common::{
    error::{Error, Kind},
    telemetry::Stage,
};
use cp_http::Client as Http;
use futures_util::stream;
use reqwest::{Body, Method};
use serde::Deserialize;
use std::{fmt, io};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::oneshot,
};

#[derive(Clone)]
pub struct Client {
    http: Http,
    bucket: String,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub generation: u64,
    pub crc32c: u32,
}

#[derive(Deserialize)]
struct Metadata {
    generation: String,
    crc32c: String,
}

impl Metadata {
    fn version(&self, kind: Kind) -> Result<Version, Error> {
        let bad = || Error::new(kind, "invalid GCS generation or CRC32C");
        let generation = self
            .generation
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(bad)?;
        let crc: [u8; 4] = STANDARD
            .decode(&self.crc32c)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(bad)?;
        Ok(Version {
            generation,
            crc32c: u32::from_be_bytes(crc),
        })
    }
}

fn validate(name: &str) -> Result<(), Error> {
    if matches!(name, "" | "." | "..") || name.len() > 1024 || name.contains(['\r', '\n']) {
        return Err(Error::new(Kind::Permanent, "invalid GCS name"));
    }
    Ok(())
}

impl Client {
    pub fn new(http: Http, bucket: &str) -> Result<Self, Error> {
        validate(bucket)?;
        if bucket.contains('/') {
            return Err(Error::new(Kind::Permanent, "invalid GCS bucket"));
        }
        Ok(Self {
            http,
            bucket: bucket.into(),
        })
    }

    /// Zero creates only if absent. Other values replace exactly that generation.
    /// On failure reconcile before retrying with the original precondition.
    pub async fn upload<R>(
        &self,
        name: &str,
        if_generation_match: u64,
        reader: R,
    ) -> Result<Version, Error>
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        validate(name)?;
        let (tx, rx) = oneshot::channel();
        // The HTTP transport pulls at most one chunk per poll. The checksum
        // arrives only on EOF, so an early server reply cannot confirm a write.
        let stream = stream::try_unfold((reader, 0u32, tx), |(mut reader, crc, tx)| async move {
            let mut part = vec![0u8; 64 * 1024];
            let n = reader.read(&mut part).await?;
            if n == 0 {
                let _ = tx.send(crc);
                return Ok::<_, io::Error>(None);
            }
            part.truncate(n);
            let crc = crc32c::crc32c_append(crc, &part);
            Ok(Some((Bytes::from(part), (reader, crc, tx))))
        });
        let meta: Metadata = self
            .http
            .send(
                Method::POST,
                &["upload", "storage", "v1", "b", &self.bucket, "o"],
                &[
                    ("name", name),
                    ("uploadType", "media"),
                    ("ifGenerationMatch", &if_generation_match.to_string()),
                ],
                Some((Body::wrap_stream(stream), "application/octet-stream")),
                Stage::Upload,
            )
            .await?
            .json()
            .await?;
        let version = meta.version(Kind::UnknownWrite)?;
        if rx.await.ok() != Some(version.crc32c) {
            return Err(Error::new(Kind::UnknownWrite, "unverified GCS upload"));
        }
        Ok(version)
    }

    /// Read the current generation after an ambiguous write, without overwriting it.
    pub async fn head(&self, name: &str) -> Result<Version, Error> {
        validate(name)?;
        let meta: Metadata = self
            .http
            .send(
                Method::GET,
                &["storage", "v1", "b", &self.bucket, "o", name],
                &[("fields", "generation,crc32c")],
                None,
                Stage::Download,
            )
            .await?
            .json()
            .await?;
        meta.version(Kind::Permanent)
    }

    /// Pass a fresh staging writer for each attempt. Discard partial output on error.
    pub async fn download<W>(
        &self,
        name: &str,
        version: Version,
        writer: &mut W,
    ) -> Result<(), Error>
    where
        W: AsyncWrite + Unpin + Send,
    {
        validate(name)?;
        if version.generation == 0 {
            return Err(Error::new(Kind::Permanent, "missing object generation"));
        }
        let mut response = self
            .http
            .send(
                Method::GET,
                &["storage", "v1", "b", &self.bucket, "o", name],
                &[
                    ("alt", "media"),
                    ("generation", &version.generation.to_string()),
                ],
                None,
                Stage::Download,
            )
            .await?;
        if response
            .header("x-goog-generation")
            .is_some_and(|g| g.parse::<u64>().ok() != Some(version.generation))
        {
            return Err(Error::new(
                Kind::Rejected,
                "GCS download generation mismatch",
            ));
        }
        let io_error = |e| Error::new(Kind::Permanent, "write GCS staging file").with_source(e);
        let mut crc = 0;
        while let Some(part) = response.chunk().await? {
            crc = crc32c::crc32c_append(crc, &part);
            writer.write_all(&part).await.map_err(io_error)?;
        }
        if crc != version.crc32c {
            return Err(Error::new(
                Kind::RetryableRead,
                "GCS download CRC32C mismatch",
            ));
        }
        writer.flush().await.map_err(io_error)
    }

    pub async fn close(&self) -> Result<(), Error> {
        self.http.close().await
    }
}
