//! Built-in TLS termination for the relay and the control plane.
//!
//! Both listeners take an optional `tls` block (`cert` + `key` PEM paths). When it is present the
//! listener serves HTTPS instead of HTTP. The obvious source of a trusted pair on a tailnet is
//! Tailscale's own `tailscale cert` (publicly trusted, MagicDNS hostname, auto-renewable); the
//! paths are read from disk at startup, so renewing the files requires a restart.
//!
//! Nothing here invents a certificate: a missing file, an unreadable file, or a key that does not
//! match the certificate is a startup error that names the file.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use rustls::ServerConfig;

/// Load a rustls server configuration from a certificate and a private key in PEM form.
///
/// Both files must exist, the certificate chain must contain at least one certificate, and the key
/// must be a PKCS#8 private key (what `tailscale cert` and `openssl req` write).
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
