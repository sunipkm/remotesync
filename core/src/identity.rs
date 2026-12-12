//! Device identity and transport security.
//!
//! Every device generates a long-lived self-signed TLS certificate on
//! first run. Its BLAKE3 fingerprint *is* the device ID. There is no CA:
//! trust is established by pairing (see `node.rs`), where both users
//! compare a 6-digit code derived from *both* fingerprints. Because the
//! TLS 1.3 handshake proves each side holds the private key for the
//! certificate it presented (mutual auth, CertificateVerify), a
//! man-in-the-middle would have to present its own certificate to each
//! side, and the two screens would then show different codes.
//!
//! After pairing, every connection is checked against the stored
//! fingerprint, the same model as SSH's known_hosts.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};

pub(crate) const CERT_FILE: &str = "identity.crt";
pub(crate) const KEY_FILE: &str = "identity.key";
/// SNI name used on every connection. Server certificates are matched by
/// fingerprint, never by name, so this is just a fixed placeholder.
pub const SERVER_NAME: &str = "remotesync";

pub struct Identity {
    pub cert: CertificateDer<'static>,
    key_pem: String,
    /// Hex BLAKE3 of the certificate DER: this device's ID.
    pub id: String,
}

impl Identity {
    pub fn load_or_create(home: &Path) -> Result<Identity> {
        std::fs::create_dir_all(home)?;
        let cert_path = home.join(CERT_FILE);
        let key_path = home.join(KEY_FILE);
        if !cert_path.exists() || !key_path.exists() {
            let generated = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])
                .context("generating device certificate")?;
            write_private(&key_path, generated.signing_key.serialize_pem().as_bytes())?;
            std::fs::write(&cert_path, generated.cert.pem())?;
        }
        let cert = CertificateDer::from_pem_file(&cert_path)
            .with_context(|| format!("reading {}", cert_path.display()))?;
        let key_pem = std::fs::read_to_string(&key_path)
            .with_context(|| format!("reading {}", key_path.display()))?;
        let cert_pem = std::fs::read_to_string(&cert_path)?;
        let id = validate(&cert_pem, &key_pem)
            .with_context(|| format!("device identity in {} is damaged", home.display()))?;
        Ok(Identity { cert, key_pem, id })
    }

    fn key(&self) -> Result<PrivateKeyDer<'static>> {
        PrivateKeyDer::from_pem_slice(self.key_pem.as_bytes())
            .map_err(|e| anyhow!("invalid identity key: {e}"))
    }

    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>> {
        let provider = provider();
        let mut cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(Arc::new(AnyCert(provider)))
            .with_single_cert(vec![self.cert.clone()], self.key()?)?;
        // Required by QUIC; harmless on TCP.
        cfg.alpn_protocols = vec![crate::transport::ALPN.to_vec()];
        Ok(Arc::new(cfg))
    }

    pub fn client_config(&self) -> Result<Arc<rustls::ClientConfig>> {
        let provider = provider();
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
            .with_client_auth_cert(vec![self.cert.clone()], self.key()?)?;
        cfg.alpn_protocols = vec![crate::transport::ALPN.to_vec()];
        Ok(Arc::new(cfg))
    }
}

/// Checks that `cert_pem` and `key_pem` form a usable identity (both
/// parse, and the key belongs to the certificate) and returns its ID.
pub fn validate(cert_pem: &str, key_pem: &str) -> Result<String> {
    let cert = CertificateDer::from_pem_slice(cert_pem.as_bytes())
        .map_err(|e| anyhow!("invalid certificate: {e}"))?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .map_err(|e| anyhow!("invalid private key: {e}"))?;
    let signer = provider()
        .key_provider
        .load_private_key(key)
        .map_err(|e| anyhow!("unsupported private key: {e}"))?;
    match rustls::sign::CertifiedKey::new(vec![cert.clone()], signer).keys_match() {
        // `Unknown`: the key type can't report its public half; the TLS
        // handshake will still catch a mismatch.
        Ok(()) | Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::Unknown)) => {}
        Err(_) => bail!("the private key doesn't belong to the certificate"),
    }
    Ok(fingerprint(&cert))
}

/// The PEM certificate and private key stored in `home`.
pub fn read_pem(home: &Path) -> Result<(String, String)> {
    let cert = std::fs::read_to_string(home.join(CERT_FILE)).context("reading identity")?;
    let key = std::fs::read_to_string(home.join(KEY_FILE)).context("reading identity")?;
    Ok((cert, key))
}

/// Replaces the identity stored in `home`. The previous one is kept as
/// `identity-backup-<time>.{crt,key}` so a mistaken import can be undone
/// by renaming the files back. Takes effect on the next start.
pub fn install(home: &Path, cert_pem: &str, key_pem: &str) -> Result<String> {
    let id = validate(cert_pem, key_pem)?;
    std::fs::create_dir_all(home)?;
    if let Ok((old_cert, old_key)) = read_pem(home) {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        write_private(
            &home.join(format!("identity-backup-{stamp}.key")),
            old_key.as_bytes(),
        )?;
        std::fs::write(home.join(format!("identity-backup-{stamp}.crt")), old_cert)?;
    }
    // A crash between the two renames leaves a mismatched pair, which
    // `load_or_create` reports (and the backup restores).
    let key_tmp = home.join(format!("{KEY_FILE}.tmp"));
    write_private(&key_tmp, key_pem.as_bytes())?;
    std::fs::rename(&key_tmp, home.join(KEY_FILE))?;
    let cert_tmp = home.join(format!("{CERT_FILE}.tmp"));
    std::fs::write(&cert_tmp, cert_pem)?;
    std::fs::rename(&cert_tmp, home.join(CERT_FILE))?;
    Ok(id)
}

/// The private key is the device's whole identity: keep it out of other
/// local users' reach where the OS lets us.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)?;
        Ok(())
    }
}

/// `ring` rather than the default aws-lc-rs: it builds with nothing but a
/// C compiler on every platform (no cmake/NASM on Windows). Its lack of
/// post-quantum key exchange is why rustls marks it deprecated.
#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub fn fingerprint(cert: &CertificateDer<'_>) -> String {
    blake3::hash(cert.as_ref()).to_hex().to_string()
}

/// A short, human-comparable form of a device ID, e.g. `3FA9-1C07`.
pub fn short_id(id: &str) -> String {
    let up = id.to_uppercase();
    if up.len() >= 8 {
        format!("{}-{}", &up[0..4], &up[4..8])
    } else {
        up
    }
}

/// The 6-digit verification code both sides show while pairing (and the
/// receiver sees when an unpaired device offers files). Order-independent
/// so both ends compute the same value.
pub fn pairing_code(a: &str, b: &str) -> String {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let mut h = blake3::Hasher::new();
    h.update(b"remotesync-pairing-v1");
    h.update(lo.as_bytes());
    h.update(hi.as_bytes());
    let bytes = h.finalize();
    let n = u32::from_le_bytes(bytes.as_bytes()[0..4].try_into().unwrap()) % 1_000_000;
    format!("{:03} {:03}", n / 1000, n % 1000)
}

pub fn server_name() -> ServerName<'static> {
    ServerName::try_from(SERVER_NAME).expect("static name is valid")
}

/// Accepts any certificate at the TLS layer, but still verifies the
/// handshake signatures, so the peer provably holds the key for the
/// certificate it presented. *Which* certificate is acceptable is decided
/// after the handshake, by comparing its fingerprint with the paired
/// device list (or by asking the user, for pairing and unpaired offers).
#[derive(Debug)]
struct AnyCert(Arc<CryptoProvider>);

impl AnyCert {
    fn algs(&self) -> &WebPkiSupportedAlgorithms {
        &self.0.signature_verification_algorithms
    }
}

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, self.algs())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, self.algs())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs().supported_schemes()
    }
}

impl ClientCertVerifier for AnyCert {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, self.algs())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, self.algs())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs().supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_code_is_symmetric_and_six_digits() {
        let a = "aa".repeat(32);
        let b = "bb".repeat(32);
        assert_eq!(pairing_code(&a, &b), pairing_code(&b, &a));
        assert_eq!(pairing_code(&a, &b).replace(' ', "").len(), 6);
        assert_ne!(pairing_code(&a, &b), pairing_code(&a, &"cc".repeat(32)));
    }
}
