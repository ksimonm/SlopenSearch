use std::path::Path;
use std::sync::{Arc, OnceLock};

use tokio_rustls::rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::WebPkiClientVerifier,
    ClientConfig, RootCertStore, ServerConfig,
};
use tokio_rustls::TlsAcceptor;

/// Returns a cached TLS `ClientConfig` loaded with system CA certificates (for outbound
/// HTTPS calls such as S3 snapshots and Alerting webhooks).
pub(crate) fn client_config() -> Result<Arc<ClientConfig>, String> {
    static CLIENT_CFG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CLIENT_CFG
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            let mut loaded = 0usize;
            let mut candidates: Vec<String> = Vec::new();
            if let Ok(p) = std::env::var("SSL_CERT_FILE") {
                if !p.trim().is_empty() {
                    candidates.push(p);
                }
            }
            for p in [
                "/etc/ssl/certs/ca-certificates.crt",
                "/etc/pki/tls/certs/ca-bundle.crt",
                "/etc/ssl/ca-bundle.pem",
                "/etc/ssl/cert.pem",
            ] {
                candidates.push(p.to_string());
            }
            for path in candidates {
                if let Ok(certs) = read_certificates(Path::new(&path)) {
                    for cert in certs {
                        if roots.add(cert).is_ok() {
                            loaded += 1;
                        }
                    }
                    if loaded > 0 {
                        break;
                    }
                }
            }
            if loaded == 0 {
                return Err(
                    "no system CA certificates found (set SSL_CERT_FILE or install ca-certificates)"
                        .into(),
                );
            }
            let mut cfg = ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            Ok(Arc::new(cfg))
        })
        .clone()
}

pub(crate) fn load_from_env() -> Result<Option<TlsAcceptor>, String> {
    let cert = std::env::var_os("SLOP_TLS_CERT_FILE").filter(|v| !v.is_empty());
    let key = std::env::var_os("SLOP_TLS_KEY_FILE").filter(|v| !v.is_empty());
    let client_ca = std::env::var_os("SLOP_TLS_CLIENT_CA_FILE").filter(|v| !v.is_empty());
    let (cert, key) = match (cert, key) {
        (None, None) if client_ca.is_none() => return Ok(None),
        (Some(cert), Some(key)) => (cert, key),
        _ => {
            return Err(
                "SLOP_TLS_CERT_FILE and SLOP_TLS_KEY_FILE are both required for HTTPS".into(),
            )
        }
    };

    let builder = ServerConfig::builder();
    let builder = if let Some(ca) = client_ca {
        let mut roots = RootCertStore::empty();
        for cert in read_certificates(Path::new(&ca))? {
            roots
                .add(cert)
                .map_err(|err| format!("invalid client CA: {err}"))?;
        }
        let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|err| format!("invalid client CA: {err}"))?;
        builder.with_client_cert_verifier(verifier)
    } else {
        builder.with_no_client_auth()
    };
    let chain = read_certificates(Path::new(&cert))?;
    let key = PrivateKeyDer::from_pem_file(&key)
        .map_err(|err| format!("could not read TLS key: {err}"))?;
    let mut config = builder
        .with_single_cert(chain, key)
        .map_err(|err| format!("invalid TLS certificate or key: {err}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Some(TlsAcceptor::from(Arc::new(config))))
}

fn read_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect)
        .map_err(|err| {
            format!(
                "could not read TLS certificates from {}: {err}",
                path.display()
            )
        })
}
