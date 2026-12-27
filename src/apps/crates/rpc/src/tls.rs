//! TLS identities are loaded once per process. Rustls authenticates the chain,
//! key and usage; dispatch also requires an unambiguous, exact DNS identity.
use std::{
    io,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::Instant,
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        ClientConfig, RootCertStore, ServerConfig,
        client::{WebPkiServerVerifier, danger::ServerCertVerifier},
        crypto::ring,
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
        server::WebPkiClientVerifier,
    },
};
use x509_cert::{
    Certificate,
    der::Decode,
    ext::pkix::{SubjectAltName, name::GeneralName},
};

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid TLS identity")
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "unexpected TLS peer")
}

pub(crate) fn require_loopback(addr: std::net::SocketAddr) -> io::Result<()> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "plaintext dispatch requires loopback",
        ))
    }
}

fn chain(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_file_iter(path)
        .map_err(|_| invalid())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid())?;
    if certs.is_empty() {
        return Err(invalid());
    }
    Ok(certs)
}

fn identity(certs: &[CertificateDer<'_>]) -> io::Result<(String, SystemTime)> {
    let mut certs = certs
        .iter()
        .map(|der| Certificate::from_der(der).map_err(|_| invalid()));
    let leaf = certs.next().ok_or_else(invalid)??.tbs_certificate;
    let (_, names) = leaf
        .get::<SubjectAltName>()
        .map_err(|_| invalid())?
        .ok_or_else(invalid)?;
    let [GeneralName::DnsName(name)] = names.0.as_slice() else {
        return Err(invalid());
    };
    let name = name.as_str();
    if !matches!(ServerName::try_from(name), Ok(ServerName::DnsName(_))) {
        return Err(invalid());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())?;
    let mut end = Duration::MAX;
    for validity in std::iter::once(Ok(leaf.validity))
        .chain(certs.map(|cert| cert.map(|c| c.tbs_certificate.validity)))
    {
        let validity = validity?;
        if validity.not_before.to_unix_duration() > now {
            return Err(invalid());
        }
        end = end.min(validity.not_after.to_unix_duration());
    }
    if end <= now {
        return Err(invalid());
    }
    Ok((name.to_owned(), UNIX_EPOCH + end))
}

struct Files {
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    expires: SystemTime,
}

impl Files {
    fn load(dir: &Path, stem: &str, expected: &str) -> io::Result<Self> {
        let certs = chain(&dir.join(format!("{stem}.crt")))?;
        let (name, expires) = identity(&certs)?;
        if name != expected {
            return Err(invalid());
        }
        let key =
            PrivateKeyDer::from_pem_file(dir.join(format!("{stem}.key"))).map_err(|_| invalid())?;
        Ok(Self {
            certs,
            key,
            expires,
        })
    }
}

/// Server credentials for the HTTPS listener, separate from the dispatch CA.
pub fn https(dir: &Path, expected: &str) -> io::Result<(TlsAcceptor, SystemTime)> {
    let files = Files::load(dir, "tls", expected)?;
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| invalid())?
        .with_no_client_auth()
        .with_single_cert(files.certs, files.key)
        .map_err(|_| invalid())?;
    Ok((TlsAcceptor::from(Arc::new(config)), files.expires))
}

#[derive(Clone)]
pub struct MutualTls {
    acceptor: TlsAcceptor,
    connector: TlsConnector,
    expires: SystemTime,
}

impl MutualTls {
    pub fn load(dir: &Path, expected: &str) -> io::Result<Self> {
        let files = Files::load(dir, "rpc", expected)?;
        let mut roots = RootCertStore::empty();
        for root in chain(&dir.join("rpc-ca.crt"))? {
            roots.add(root).map_err(|_| invalid())?;
        }
        let roots = Arc::new(roots);
        let provider = Arc::new(ring::default_provider());
        let clients = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
            .build()
            .map_err(|_| invalid())?;
        let servers = WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
            .build()
            .map_err(|_| invalid())?;
        let now = UnixTime::now();
        let (leaf, issuers) = files.certs.split_first().ok_or_else(invalid)?;
        clients
            .verify_client_cert(leaf, issuers, now)
            .map_err(|_| invalid())?;
        servers
            .verify_server_cert(
                leaf,
                issuers,
                &expected.try_into().map_err(|_| invalid())?,
                &[],
                now,
            )
            .map_err(|_| invalid())?;
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|_| invalid())?
            .with_client_cert_verifier(clients)
            .with_single_cert(files.certs.clone(), files.key.clone_key())
            .map_err(|_| invalid())?;
        let client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| invalid())?
            .with_webpki_verifier(servers)
            .with_client_auth_cert(files.certs, files.key)
            .map_err(|_| invalid())?;
        Ok(Self {
            acceptor: TlsAcceptor::from(Arc::new(server)),
            connector: TlsConnector::from(Arc::new(client)),
            expires: files.expires,
        })
    }

    pub fn expires_at(&self) -> SystemTime {
        self.expires
    }

    fn peer(&self, certs: Option<&[CertificateDer<'_>]>) -> io::Result<(String, Instant)> {
        let (name, end) = identity(certs.ok_or_else(denied)?)?;
        let remaining = end
            .min(self.expires)
            .duration_since(SystemTime::now())
            .map_err(|_| denied())?;
        Ok((name, Instant::now() + remaining))
    }

    pub(crate) async fn connect(
        &self,
        stream: TcpStream,
        expected: &str,
    ) -> io::Result<Connection> {
        let name = ServerName::try_from(expected.to_owned()).map_err(|_| invalid())?;
        let stream = self.connector.connect(name, stream).await?;
        let (peer, end) = self.peer(stream.get_ref().1.peer_certificates())?;
        if peer != expected {
            return Err(denied());
        }
        Ok(Connection {
            stream: Box::new(stream),
            end: Some(end),
        })
    }

    async fn accept(&self, stream: TcpStream) -> io::Result<(Connection, String)> {
        let stream = self.acceptor.accept(stream).await?;
        let (peer, end) = self.peer(stream.get_ref().1.peer_certificates())?;
        Ok((
            Connection {
                stream: Box::new(stream),
                end: Some(end),
            },
            peer,
        ))
    }
}

pub(crate) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub(crate) struct Connection {
    pub stream: Box<dyn Stream>,
    pub end: Option<Instant>,
}

impl Connection {
    pub async fn accept(
        socket: TcpStream,
        tls: Option<MutualTls>,
        budget: Duration,
    ) -> io::Result<(Self, Option<String>)> {
        let Some(tls) = tls else {
            return Ok((socket.into(), None));
        };
        let (link, identity) = tokio::time::timeout(budget, tls.accept(socket)).await??;
        Ok((link, Some(identity)))
    }
}

impl From<TcpStream> for Connection {
    fn from(stream: TcpStream) -> Self {
        Self {
            stream: Box::new(stream),
            end: None,
        }
    }
}

/// Multiplexed connections must not outlive either identity.
pub(crate) async fn until_expiry(end: Option<Instant>, run: impl Future) {
    if let Some(end) = end {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(end) => (),
            _ = run => (),
        }
    } else {
        run.await;
    }
}
