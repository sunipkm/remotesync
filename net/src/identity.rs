//! Device identity and transport security.
//!
//! Every device generates a long-lived self-signed TLS certificate on
//! first run. Its BLAKE3 fingerprint *is* the device ID. There is no CA:
//! trust is established by pairing (see `node/`), where both users
//! compare a 6-digit code derived from *both* fingerprints. Because the
//! TLS 1.3 handshake proves each side holds the private key for the
//! certificate it presented (mutual auth, CertificateVerify), a
//! man-in-the-middle would have to present its own certificate to each
//! side, and the two screens would then show different codes.
//!
//! After pairing, every connection is checked against the stored
//! fingerprint, the same model as SSH's known_hosts.
//!
//! The key is Ed25519, and the same key is the device's iroh secret key:
//! its iroh endpoint ID is the public key inside the certificate, so a
//! device reached over iroh proves the same identity (see
//! [`cert_public_key`]). It also signs device endorsements.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};

pub const CERT_FILE: &str = "identity.crt";
pub const KEY_FILE: &str = "identity.key";
/// In place of [`KEY_FILE`] while RemoteSync's Windows service holds the
/// key (see `remotesync_core::winservice`): a new identity is never made
/// there, as that would make this a different device.
pub const HELD_FILE: &str = "identity.held";
/// SNI name used on every connection. Server certificates are matched by
/// fingerprint, never by name, so this is just a fixed placeholder.
pub const SERVER_NAME: &str = "remotesync";

#[derive(Clone)]
pub struct Identity {
    pub cert: CertificateDer<'static>,
    key_pem: String,
    /// Hex BLAKE3 of the certificate DER: this device's ID.
    pub id: String,
    /// The certificate's Ed25519 key (checked at load).
    public_key: [u8; 32],
}

impl Identity {
    pub fn load_or_create(home: &Path) -> Result<Identity> {
        std::fs::create_dir_all(home)?;
        let cert_path = home.join(CERT_FILE);
        let key_path = home.join(KEY_FILE);
        if !key_path.exists() && home.join(HELD_FILE).exists() {
            bail!(
                "this device's key is held by RemoteSync's service, which is not running \
                 (start the RemoteSync service, or turn off Keep running when logged out)"
            );
        }
        if !cert_path.exists() || !key_path.exists() {
            let (cert_pem, key_pem) = generate()?;
            write_private(&key_path, key_pem.as_bytes())?;
            std::fs::write(&cert_path, cert_pem)?;
        }
        let cert = CertificateDer::from_pem_file(&cert_path)
            .with_context(|| format!("reading {}", cert_path.display()))?;
        let key_pem = std::fs::read_to_string(&key_path)
            .with_context(|| format!("reading {}", key_path.display()))?;
        let cert_pem = std::fs::read_to_string(&cert_path)?;
        let id = validate(&cert_pem, &key_pem)
            .with_context(|| format!("device identity in {} is damaged", home.display()))?;
        let public_key = cert_public_key(cert.as_ref())
            .with_context(|| format!("device identity in {} is damaged", home.display()))?;
        Ok(Identity {
            cert,
            key_pem,
            id,
            public_key,
        })
    }

    /// An identity from its certificate and key in PEM, as the Windows
    /// service hands them to the node it starts (never written to disk).
    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Identity> {
        let id = validate(cert_pem, key_pem)?;
        let cert = CertificateDer::from_pem_slice(cert_pem.as_bytes())
            .map_err(|e| anyhow!("invalid identity certificate: {e}"))?;
        let public_key = cert_public_key(cert.as_ref()).context("invalid identity certificate")?;
        Ok(Identity {
            cert,
            key_pem: key_pem.to_string(),
            id,
            public_key,
        })
    }

    /// A new identity in memory only, never saved: for a process that needs
    /// a `Node` but never connects as this device (the app as the window of
    /// the Windows service's node, which holds the key).
    pub fn ephemeral() -> Result<Identity> {
        let (cert_pem, key_pem) = generate()?;
        Identity::from_pem(&cert_pem, &key_pem)
    }

    /// Whether `home`'s key is held by the Windows service ([`HELD_FILE`]).
    pub fn held(home: &Path) -> bool {
        home.join(HELD_FILE).exists() && !home.join(KEY_FILE).exists()
    }

    /// The Ed25519 signing key (also the iroh secret key).
    pub fn signing_key(&self) -> Result<ed25519_dalek::SigningKey> {
        signing_key(&self.key_pem)
    }

    /// The Ed25519 public key: the device's iroh endpoint ID.
    pub fn public_key(&self) -> [u8; 32] {
        self.public_key
    }

    pub fn sign(&self, msg: &[u8]) -> Result<[u8; 64]> {
        use ed25519_dalek::Signer;
        Ok(self.signing_key()?.sign(msg).to_bytes())
    }

    fn key(&self) -> Result<PrivateKeyDer<'static>> {
        PrivateKeyDer::from_pem_slice(self.key_pem.as_bytes())
            .map_err(|e| anyhow!("invalid identity key: {e}"))
    }

    /// TLS for accepting connections. `alpns`: the protocols this side
    /// speaks, preferred first (the newest version); the connection uses
    /// the first of them the other side offers too.
    pub fn server_config(&self, alpns: &[Vec<u8>]) -> Result<Arc<rustls::ServerConfig>> {
        let provider = provider();
        let mut cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(Arc::new(AnyCert(provider)))
            .with_single_cert(vec![self.cert.clone()], self.key()?)?;
        // Required by QUIC; on TCP too, it's how versions are agreed.
        cfg.alpn_protocols = alpns.to_vec();
        Ok(Arc::new(cfg))
    }

    /// TLS for connecting: offers `alpns` (see [`Identity::server_config`]).
    pub fn client_config(&self, alpns: &[Vec<u8>]) -> Result<Arc<rustls::ClientConfig>> {
        let provider = provider();
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
            .with_client_auth_cert(vec![self.cert.clone()], self.key()?)?;
        cfg.alpn_protocols = alpns.to_vec();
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
    if cert_public_key(cert.as_ref()).is_none() {
        bail!("not an Ed25519 identity (RemoteSync needs one)");
    }
    signing_key(key_pem)?;
    Ok(fingerprint(&cert))
}

/// A new self-signed Ed25519 certificate and its key, as PEM.
pub fn generate() -> Result<(String, String)> {
    let key =
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).context("generating device key")?;
    let cert = rcgen::CertificateParams::new(vec![SERVER_NAME.to_string()])?
        .self_signed(&key)
        .context("generating device certificate")?;
    Ok((cert.pem(), key.serialize_pem()))
}

fn signing_key(key_pem: &str) -> Result<ed25519_dalek::SigningKey> {
    use ed25519_dalek::pkcs8::DecodePrivateKey;
    ed25519_dalek::SigningKey::from_pkcs8_pem(key_pem)
        .map_err(|e| anyhow!("not an Ed25519 private key: {e}"))
}

/// DER prefix of an Ed25519 SubjectPublicKeyInfo (OID 1.3.101.112); the
/// 32-byte key follows it.
const ED25519_SPKI: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// The Ed25519 public key in a device certificate: the device's iroh
/// endpoint ID. `None` for any other kind of certificate.
pub fn cert_public_key(cert: &[u8]) -> Option<[u8; 32]> {
    let at = cert
        .windows(ED25519_SPKI.len())
        .position(|w| w == ED25519_SPKI)?;
    cert.get(at + ED25519_SPKI.len()..at + ED25519_SPKI.len() + 32)?
        .try_into()
        .ok()
}

/// Checks an Ed25519 signature by `public_key`.
pub fn verify(public_key: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    use ed25519_dalek::Verifier;
    ed25519_dalek::VerifyingKey::from_bytes(public_key).is_ok_and(|k| {
        k.verify(msg, &ed25519_dalek::Signature::from_bytes(sig))
            .is_ok()
    })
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
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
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
pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub fn fingerprint(cert: &CertificateDer<'_>) -> String {
    blake3::hash(cert.as_ref()).to_hex().to_string()
}

/// A short, human-comparable form of a device ID, e.g. `3FA9-1C07`.
pub fn short_id(id: &str) -> String {
    let up = id.to_uppercase();
    // `get`, not slicing: an ID from elsewhere may not be ASCII.
    match (up.get(..4), up.get(4..8)) {
        (Some(a), Some(b)) => format!("{a}-{b}"),
        _ => up,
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
    let b = bytes.as_bytes();
    let n = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) % 1_000_000;
    format!("{:03} {:03}", n / 1000, n % 1000)
}

pub fn server_name() -> Result<ServerName<'static>> {
    ServerName::try_from(SERVER_NAME).map_err(|e| anyhow::anyhow!("TLS name: {e}"))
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
    fn a_held_key_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let id = Identity::load_or_create(home).unwrap();
        // The service took the key: the home keeps the certificate and the
        // marker, and refuses to make a new identity (another device).
        std::fs::remove_file(home.join(KEY_FILE)).unwrap();
        std::fs::write(home.join(HELD_FILE), "held").unwrap();
        assert!(Identity::held(home));
        assert!(Identity::load_or_create(home).is_err());
        assert!(!home.join(KEY_FILE).exists());
        // The stand-in for the service's window is another identity, unsaved.
        let stand_in = Identity::ephemeral().unwrap();
        assert_ne!(stand_in.id, id.id);
        assert!(!home.join(KEY_FILE).exists());
    }

    #[test]
    fn pairing_code_is_symmetric_and_six_digits() {
        let a = "aa".repeat(32);
        let b = "bb".repeat(32);
        assert_eq!(pairing_code(&a, &b), pairing_code(&b, &a));
        assert_eq!(pairing_code(&a, &b).replace(' ', "").len(), 6);
        assert_ne!(pairing_code(&a, &b), pairing_code(&a, &"cc".repeat(32)));
    }

    #[test]
    fn one_ed25519_key_for_tls_iroh_and_signatures() {
        let dir = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create(dir.path()).unwrap();
        let sk = id.signing_key().unwrap();
        // The certificate's key is the signing key, i.e. the iroh endpoint ID.
        assert_eq!(id.public_key(), sk.verifying_key().to_bytes());
        let sig = id.sign(b"hello").unwrap();
        assert!(verify(&id.public_key(), b"hello", &sig));
        assert!(!verify(&id.public_key(), b"hellO", &sig));
        // Reloading gives the same identity.
        let again = Identity::load_or_create(dir.path()).unwrap();
        assert_eq!(again.id, id.id);
        id.server_config(&[b"test/1".to_vec()]).unwrap();
        id.client_config(&[b"test/1".to_vec()]).unwrap();
    }

    #[test]
    fn short_ids_never_split_a_character() {
        assert_eq!(short_id("3fa91c07abcd"), "3FA9-1C07");
        assert_eq!(short_id("abc"), "ABC");
        // Not hex (from elsewhere): shown as is, no crash.
        assert_eq!(short_id("ééééé"), "ÉÉ-ÉÉ");
        assert_eq!(short_id("aé€bcdefgh"), "AÉ€BCDEFGH");
    }
}
