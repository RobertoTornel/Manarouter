use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use rustls::ServerConfig;

pub fn server_config(cert_path: &Path, key_path: &Path) -> Result<ServerConfig, String> {
    let cert_file = File::open(cert_path).map_err(|e| {
        format!(
            "cannot read the TLS certificate {}: {e}",
            cert_path.display()
        )
    })?;
    let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
        rustls_pemfile::certs(&mut BufReader::new(cert_file))
            .collect::<Result<_, _>>()
            .map_err(|e| {
                format!(
                    "the TLS certificate {} is not valid PEM: {e}",
                    cert_path.display()
                )
            })?;
    if certs.is_empty() {
        return Err(format!(
            "the TLS certificate {} contains no certificates",
            cert_path.display()
        ));
    }

    let key_file = File::open(key_path).map_err(|e| {
        format!(
            "cannot read the TLS private key {}: {e}",
            key_path.display()
        )
    })?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_file))
        .map_err(|e| {
            format!(
                "the TLS private key {} is not valid PEM: {e}",
                key_path.display()
            )
        })?
        .ok_or_else(|| {
            format!(
                "the TLS private key {} contains no PKCS#8 key",
                key_path.display()
            )
        })?;

    ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("the TLS certificate and key do not match: {e}"))
}
