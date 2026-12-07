//! The system certificate store, which registry clients trust on top of
//! oci-client's bundled Mozilla roots, as Docker does.

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use oci_client::client::{Certificate, CertificateEncoding};
use tokio::sync::OnceCell;

static ROOT_CERTIFICATES: OnceCell<Vec<Certificate>> = OnceCell::const_new();

/// Take a process-wide snapshot of the system roots on first use. Changes to
/// the host store, `SSL_CERT_FILE`, or `SSL_CERT_DIR` require a restart.
pub(super) async fn root_certificates() -> BoxliteResult<&'static [Certificate]> {
    spawn_load_root_certificates(&ROOT_CERTIFICATES, load_root_certificates).await
}

async fn spawn_load_root_certificates<F>(
    cell: &OnceCell<Vec<Certificate>>,
    load_fn: F,
) -> BoxliteResult<&[Certificate]>
where
    F: FnOnce() -> BoxliteResult<Vec<Certificate>> + Send + 'static,
{
    cell.get_or_try_init(|| async move {
        tokio::task::spawn_blocking(load_fn)
            .await
            .map_err(|e| {
                BoxliteError::Internal(format!("system certificate store task failed: {e}"))
            })?
            .inspect_err(
                |e| tracing::warn!(error = %e, "could not read the system certificate store"),
            )
    })
    .await
    .map(Vec::as_slice)
}

fn load_root_certificates() -> BoxliteResult<Vec<Certificate>> {
    let loaded = rustls_native_certs::load_native_certs();
    certs_from_parts(loaded.certs, &loaded.errors)
}

fn certs_from_parts<C: AsRef<[u8]>, E: std::fmt::Display>(
    certs: Vec<C>,
    errors: &[E],
) -> BoxliteResult<Vec<Certificate>> {
    for error in errors {
        tracing::debug!("skipped part of the system certificate store: {error}");
    }
    let valid: Vec<Certificate> = certs
        .into_iter()
        // oci-client adds extra roots strictly: one legacy certificate that
        // rustls cannot parse would otherwise fail every pull.
        .filter(|cert| webpki::anchor_from_trusted_cert(&cert.as_ref().into()).is_ok())
        .map(|cert| Certificate {
            encoding: CertificateEncoding::Der,
            data: cert.as_ref().to_vec(),
        })
        .collect();
    if valid.is_empty() && !errors.is_empty() {
        let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();
        return Err(BoxliteError::Config(format!(
            "could not read the system certificate store: {}",
            messages.join("; ")
        )));
    }
    Ok(valid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_ca_der() -> Vec<u8> {
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        cert.der().as_ref().to_vec()
    }

    fn test_ca_pem() -> String {
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().pem()
    }

    #[test]
    fn certs_from_parts_allows_empty_when_no_errors() {
        let certs = certs_from_parts::<Vec<u8>, &str>(Vec::new(), &[])
            .expect("empty store without errors is valid");
        assert!(certs.is_empty());
    }

    #[test]
    fn certs_from_parts_errors_when_empty_with_errors() {
        let err = certs_from_parts::<Vec<u8>, _>(Vec::new(), &["missing cert file"])
            .expect_err("empty store with load errors must fail rather than cache empty roots");
        assert!(
            err.to_string().contains("system certificate store"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn certs_from_parts_keeps_valid_certs_on_partial_errors_and_skips_corrupt() {
        let valid = test_ca_der();
        let corrupt = vec![0x30, 0x03, 0x01, 0x01, 0xff];
        let certs = certs_from_parts(vec![corrupt, valid.clone()], &["unreadable extra dir"])
            .expect("partial errors with at least one cert should succeed");
        assert_eq!(certs.len(), 1);
        assert_eq!(certs[0].data, valid);
    }

    #[test]
    fn certs_from_parts_errors_when_only_corrupt_der_and_errors() {
        let corrupt = vec![0x30, 0x03, 0x01, 0x01, 0xff];
        let err = certs_from_parts(vec![corrupt], &["unreadable extra dir"])
            .expect_err("only corrupt DER with load errors must fail rather than cache empty");
        assert!(
            err.to_string().contains("system certificate store"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn certs_from_parts_allows_only_corrupt_der_when_no_errors() {
        let corrupt = vec![0x30, 0x03, 0x01, 0x01, 0xff];
        let certs = certs_from_parts::<Vec<u8>, &str>(vec![corrupt], &[])
            .expect("corrupt-only store without load errors should return empty");
        assert!(certs.is_empty());
    }

    #[tokio::test]
    async fn spawn_load_root_certificates_retries_after_join_error() {
        let cell = OnceCell::new();
        let attempts = Arc::new(AtomicUsize::new(0));

        let attempts_first = Arc::clone(&attempts);
        let err = spawn_load_root_certificates(&cell, move || {
            attempts_first.fetch_add(1, Ordering::SeqCst);
            panic!("simulated blocking task panic");
        })
        .await
        .expect_err("blocking task panic must surface as Err");
        assert!(err.to_string().contains("task failed"), "unexpected: {err}");

        let valid = test_ca_der();
        let expected_bytes = valid.clone();
        let attempts_second = Arc::clone(&attempts);
        let certs = spawn_load_root_certificates(&cell, move || {
            attempts_second.fetch_add(1, Ordering::SeqCst);
            Ok(vec![Certificate {
                encoding: CertificateEncoding::Der,
                data: valid,
            }])
        })
        .await
        .expect("subsequent call after JoinError must retry and succeed");
        assert_eq!(certs.len(), 1);
        assert_eq!(certs[0].data, expected_bytes);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // Cached after success: loader is not invoked again.
        let attempts_third = Arc::clone(&attempts);
        let cached = spawn_load_root_certificates(&cell, move || {
            attempts_third.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        })
        .await
        .unwrap();
        assert!(std::ptr::eq(certs, cached));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn root_certificates_retries_after_unreadable_ssl_cert_file_recovers() {
        use std::time::Duration;
        use tokio::time::timeout;

        const CHILD_CERT_FILE_ENV: &str = "BOXLITE_TEST_SYSTEM_TRUST_RETRY_CERT_FILE";
        if let Some(cert_file) = std::env::var_os(CHILD_CERT_FILE_ENV) {
            let cert_path = std::path::PathBuf::from(cert_file);
            assert!(
                !cert_path.exists(),
                "child must start with missing SSL_CERT_FILE"
            );

            root_certificates()
                .await
                .expect_err("unreadable SSL_CERT_FILE must fail instead of caching empty roots");

            std::fs::write(&cert_path, test_ca_pem()).unwrap();

            let loaded = root_certificates()
                .await
                .expect("retry after SSL_CERT_FILE becomes readable must succeed");
            assert!(
                !loaded.is_empty(),
                "recovered SSL_CERT_FILE must yield the CA certificate"
            );
            let cached = root_certificates().await.unwrap();
            assert!(std::ptr::eq(loaded, cached));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("ca.pem");
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "images::system_trust::tests::root_certificates_retries_after_unreadable_ssl_cert_file_recovers",
                "--nocapture",
            ])
            .env(CHILD_CERT_FILE_ENV, &cert_path)
            .env("SSL_CERT_FILE", &cert_path)
            .env_remove("SSL_CERT_DIR")
            .kill_on_drop(true);
        let output = timeout(Duration::from_secs(10), command.output())
            .await
            .expect("isolated system_trust retry test must finish")
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated system_trust retry test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
}
