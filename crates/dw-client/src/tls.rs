//! Post-Quantum TLS configuration (`DW-1503`, `DW-1529`).
//!
//! Configures `rustls` backed by `aws-lc-rs` (with zero `ring` dependency) and
//! explicitly orders key exchange groups so ML-KEM hybrids are always offered
//! first, followed by NIST P-384 before 256-bit classical curves:
//!
//! 1. `SecP384r1MLKEM1024` (`0x11ed`, RFC 10024 / CNSA 2.0 hybrid)
//! 2. `X25519MLKEM768` (`0x11ec`, RFC 10024 hybrid)
//! 3. `secp384r1` (`0x0018`, NIST P-384)
//! 4. `X25519` (`0x001d`)
//! 5. `secp256r1` (`0x0017`, NIST P-256)

use rustls::crypto::aws_lc_rs::{self, kx_group};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion, RootCertStore};
use std::sync::{Arc, OnceLock};

/// IANA TLS `NamedGroup` codepoint for `SecP384r1MLKEM1024` (RFC 10024).
pub const SECP384R1_MLKEM1024_CODEPOINT: u16 = 0x11ed;

const SECP384R1_SHARE_LEN: usize = 97;
const MLKEM1024_ENCAPS_KEY_LEN: usize = 1568;
const MLKEM1024_CIPHERTEXT_LEN: usize = 1568;
const INVALID_KEY_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

/// RFC 10024 `SecP384r1MLKEM1024` (`0x11ed`) PQ/T hybrid key exchange group.
///
/// Per RFC 10024 and NIST SP 800-56C rev 2, NIST-curve hybrids concatenate the
/// ECDHE component before the ML-KEM-1024 component in both key shares and the
/// combined shared secret (`Z' = Z_secp384r1 || Z_mlkem1024`).
pub static SECP384R1_MLKEM1024: &dyn SupportedKxGroup = &SecP384r1MlKem1024;

#[derive(Debug)]
struct SecP384r1MlKem1024;

impl SupportedKxGroup for SecP384r1MlKem1024 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let classical = kx_group::SECP384R1.start()?;
        let post_quantum = kx_group::MLKEM1024.start()?;

        debug_assert_eq!(classical.pub_key().len(), SECP384R1_SHARE_LEN);
        debug_assert_eq!(post_quantum.pub_key().len(), MLKEM1024_ENCAPS_KEY_LEN);

        let mut combined_pub_key =
            Vec::with_capacity(SECP384R1_SHARE_LEN + MLKEM1024_ENCAPS_KEY_LEN);
        combined_pub_key.extend_from_slice(classical.pub_key());
        combined_pub_key.extend_from_slice(post_quantum.pub_key());

        Ok(Box::new(ActiveSecP384r1MlKem1024 {
            classical,
            post_quantum,
            combined_pub_key,
        }))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if client_share.len() != SECP384R1_SHARE_LEN + MLKEM1024_ENCAPS_KEY_LEN {
            return Err(INVALID_KEY_SHARE);
        }
        let (classical_share, pq_share) = client_share.split_at(SECP384R1_SHARE_LEN);

        let cl = kx_group::SECP384R1.start_and_complete(classical_share)?;
        let pq = kx_group::MLKEM1024.start_and_complete(pq_share)?;

        let mut combined_pub_key = Vec::with_capacity(cl.pub_key.len() + pq.pub_key.len());
        combined_pub_key.extend_from_slice(&cl.pub_key);
        combined_pub_key.extend_from_slice(&pq.pub_key);

        let mut secret =
            Vec::with_capacity(cl.secret.secret_bytes().len() + pq.secret.secret_bytes().len());
        secret.extend_from_slice(cl.secret.secret_bytes());
        secret.extend_from_slice(pq.secret.secret_bytes());

        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: combined_pub_key,
            secret: SharedSecret::from(secret),
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::from(SECP384R1_MLKEM1024_CODEPOINT)
    }

    fn fips(&self) -> bool {
        // SP 800-56C rev 2: classical P-384 shared secret Z appears first in Z' = Z || T.
        kx_group::SECP384R1.fips()
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveSecP384r1MlKem1024 {
    classical: Box<dyn ActiveKeyExchange>,
    post_quantum: Box<dyn ActiveKeyExchange>,
    combined_pub_key: Vec<u8>,
}

impl ActiveKeyExchange for ActiveSecP384r1MlKem1024 {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        if peer_pub_key.len() != SECP384R1_SHARE_LEN + MLKEM1024_CIPHERTEXT_LEN {
            return Err(INVALID_KEY_SHARE);
        }
        let (classical_share, pq_share) = peer_pub_key.split_at(SECP384R1_SHARE_LEN);

        let cl = self.classical.complete(classical_share)?;
        let pq = self.post_quantum.complete(pq_share)?;

        let mut secret = Vec::with_capacity(cl.secret_bytes().len() + pq.secret_bytes().len());
        secret.extend_from_slice(cl.secret_bytes());
        secret.extend_from_slice(pq.secret_bytes());

        Ok(SharedSecret::from(secret))
    }

    fn pub_key(&self) -> &[u8] {
        &self.combined_pub_key
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::from(SECP384R1_MLKEM1024_CODEPOINT)
    }
}

/// Returns Doubleword's post-quantum [`CryptoProvider`] backed by `aws-lc-rs`.
///
/// Key exchange groups are ordered explicitly per `DW-1503`:
/// `[SecP384r1MLKEM1024, X25519MLKEM768, SECP384R1, X25519, SECP256R1]`.
pub fn pqc_crypto_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            let mut provider = aws_lc_rs::default_provider();
            provider.kx_groups = vec![
                SECP384R1_MLKEM1024,
                kx_group::X25519MLKEM768,
                kx_group::SECP384R1,
                kx_group::X25519,
                kx_group::SECP256R1,
            ];
            Arc::new(provider)
        })
        .clone()
}

/// Idempotently installs [`pqc_crypto_provider`] as the process-default `rustls` provider.
///
/// If an embedding application already installed a process-wide provider, this is a
/// safe no-op; [`pqc_client_config`] and [`client_builder`] still bind directly to
/// [`pqc_crypto_provider`] so `dw-client` connections always offer ML-KEM first.
pub fn install_pqc_crypto_provider() {
    static INSTALL: OnceLock<()> = OnceLock::new();
    INSTALL.get_or_init(|| {
        let _ = CryptoProvider::install_default((*pqc_crypto_provider()).clone());
    });
}

/// Builds a `rustls::ClientConfig` pinned to [`pqc_crypto_provider`] and `roots`.
pub fn pqc_client_config_with_roots(roots: RootCertStore) -> rustls::ClientConfig {
    install_pqc_crypto_provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(pqc_crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("default TLS 1.3 / 1.2 protocol versions are valid")
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    tls
}

/// Builds a `rustls::ClientConfig` pinned to [`pqc_crypto_provider`] and Mozilla WebPKI roots.
pub fn pqc_client_config() -> rustls::ClientConfig {
    static CONFIG: OnceLock<rustls::ClientConfig> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            pqc_client_config_with_roots(roots)
        })
        .clone()
}

/// Returns a `reqwest::ClientBuilder` preconfigured with Doubleword's PQC TLS profile.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().use_preconfigured_tls(pqc_client_config())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use std::io::{Read, Write};

    // Self-contained P-384 test CA + `localhost` server leaf valid 2026–2126.
    const CA_CERT_DER: &[u8] = &[
        48, 130, 1, 224, 48, 130, 1, 102, 160, 3, 2, 1, 2, 2, 20, 114, 42, 50, 238, 165, 31, 104,
        118, 10, 252, 99, 88, 200, 204, 127, 87, 175, 77, 222, 218, 48, 10, 6, 8, 42, 134, 72, 206,
        61, 4, 3, 2, 48, 30, 49, 28, 48, 26, 6, 3, 85, 4, 3, 12, 19, 68, 87, 32, 84, 101, 115, 116,
        32, 80, 81, 67, 32, 82, 111, 111, 116, 32, 67, 65, 48, 32, 23, 13, 50, 54, 49, 50, 48, 52,
        49, 50, 51, 57, 49, 54, 90, 24, 15, 50, 49, 50, 54, 49, 49, 49, 48, 49, 50, 51, 57, 49, 54,
        90, 48, 30, 49, 28, 48, 26, 6, 3, 85, 4, 3, 12, 19, 68, 87, 32, 84, 101, 115, 116, 32, 80,
        81, 67, 32, 82, 111, 111, 116, 32, 67, 65, 48, 118, 48, 16, 6, 7, 42, 134, 72, 206, 61, 2,
        1, 6, 5, 43, 129, 4, 0, 34, 3, 98, 0, 4, 3, 136, 216, 131, 157, 41, 35, 50, 242, 28, 3, 48,
        168, 100, 105, 19, 240, 163, 10, 39, 69, 30, 42, 11, 103, 142, 113, 54, 19, 199, 29, 99,
        164, 164, 27, 92, 23, 215, 111, 135, 108, 177, 70, 201, 69, 114, 173, 213, 247, 87, 16,
        135, 180, 147, 42, 17, 68, 193, 218, 42, 185, 3, 235, 76, 243, 196, 223, 113, 41, 40, 180,
        47, 118, 215, 73, 197, 145, 9, 115, 137, 100, 89, 157, 6, 162, 7, 118, 215, 124, 179, 245,
        107, 217, 0, 50, 36, 163, 99, 48, 97, 48, 29, 6, 3, 85, 29, 14, 4, 22, 4, 20, 130, 56, 183,
        33, 202, 153, 91, 126, 173, 209, 170, 84, 66, 75, 238, 108, 23, 191, 178, 214, 48, 31, 6,
        3, 85, 29, 35, 4, 24, 48, 22, 128, 20, 130, 56, 183, 33, 202, 153, 91, 126, 173, 209, 170,
        84, 66, 75, 238, 108, 23, 191, 178, 214, 48, 15, 6, 3, 85, 29, 19, 1, 1, 255, 4, 5, 48, 3,
        1, 1, 255, 48, 14, 6, 3, 85, 29, 15, 1, 1, 255, 4, 4, 3, 2, 1, 6, 48, 10, 6, 8, 42, 134,
        72, 206, 61, 4, 3, 2, 3, 104, 0, 48, 101, 2, 48, 47, 238, 106, 123, 156, 212, 244, 5, 92,
        59, 29, 168, 123, 9, 198, 191, 201, 17, 114, 51, 156, 84, 173, 223, 141, 78, 17, 72, 84,
        182, 175, 252, 10, 112, 207, 204, 93, 217, 74, 119, 248, 241, 237, 221, 197, 214, 39, 224,
        2, 49, 0, 242, 108, 51, 198, 202, 155, 211, 159, 222, 98, 167, 92, 192, 28, 141, 164, 251,
        199, 178, 77, 56, 6, 242, 198, 187, 127, 119, 61, 7, 167, 15, 193, 26, 162, 144, 194, 163,
        201, 21, 95, 183, 109, 146, 150, 8, 197, 61, 163,
    ];

    const SERVER_CERT_DER: &[u8] = &[
        48, 130, 2, 6, 48, 130, 1, 140, 160, 3, 2, 1, 2, 2, 20, 40, 205, 31, 3, 190, 87, 222, 101,
        129, 51, 196, 191, 24, 15, 144, 61, 250, 134, 32, 123, 48, 10, 6, 8, 42, 134, 72, 206, 61,
        4, 3, 2, 48, 30, 49, 28, 48, 26, 6, 3, 85, 4, 3, 12, 19, 68, 87, 32, 84, 101, 115, 116, 32,
        80, 81, 67, 32, 82, 111, 111, 116, 32, 67, 65, 48, 32, 23, 13, 50, 54, 49, 50, 48, 52, 49,
        50, 51, 57, 49, 54, 90, 24, 15, 50, 49, 50, 54, 49, 49, 49, 48, 49, 50, 51, 57, 49, 54, 90,
        48, 20, 49, 18, 48, 16, 6, 3, 85, 4, 3, 12, 9, 108, 111, 99, 97, 108, 104, 111, 115, 116,
        48, 118, 48, 16, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 5, 43, 129, 4, 0, 34, 3, 98, 0, 4,
        106, 208, 179, 88, 7, 189, 26, 22, 176, 188, 208, 228, 159, 157, 232, 253, 99, 139, 152,
        94, 246, 235, 255, 117, 200, 97, 167, 136, 104, 221, 61, 157, 228, 49, 255, 97, 160, 66, 5,
        235, 99, 209, 135, 128, 107, 51, 25, 16, 74, 215, 191, 182, 229, 113, 189, 33, 106, 186,
        101, 117, 220, 73, 235, 208, 82, 186, 215, 150, 107, 132, 72, 33, 161, 186, 135, 168, 127,
        216, 39, 11, 71, 251, 95, 17, 63, 190, 117, 168, 52, 186, 21, 225, 82, 4, 181, 252, 163,
        129, 146, 48, 129, 143, 48, 12, 6, 3, 85, 29, 19, 1, 1, 255, 4, 2, 48, 0, 48, 14, 6, 3, 85,
        29, 15, 1, 1, 255, 4, 4, 3, 2, 7, 128, 48, 19, 6, 3, 85, 29, 37, 4, 12, 48, 10, 6, 8, 43,
        6, 1, 5, 5, 7, 3, 1, 48, 26, 6, 3, 85, 29, 17, 4, 19, 48, 17, 130, 9, 108, 111, 99, 97,
        108, 104, 111, 115, 116, 135, 4, 127, 0, 0, 1, 48, 29, 6, 3, 85, 29, 14, 4, 22, 4, 20, 87,
        64, 156, 8, 205, 155, 213, 137, 122, 175, 192, 76, 213, 203, 206, 208, 245, 165, 93, 226,
        48, 31, 6, 3, 85, 29, 35, 4, 24, 48, 22, 128, 20, 130, 56, 183, 33, 202, 153, 91, 126, 173,
        209, 170, 84, 66, 75, 238, 108, 23, 191, 178, 214, 48, 10, 6, 8, 42, 134, 72, 206, 61, 4,
        3, 2, 3, 104, 0, 48, 101, 2, 49, 0, 253, 156, 255, 237, 164, 251, 163, 97, 99, 130, 236,
        17, 104, 215, 230, 7, 157, 255, 48, 161, 87, 239, 26, 97, 224, 111, 176, 102, 148, 173, 95,
        157, 55, 69, 128, 35, 58, 99, 4, 209, 68, 89, 144, 134, 140, 3, 156, 170, 2, 48, 117, 250,
        35, 193, 228, 210, 19, 91, 81, 82, 93, 151, 156, 116, 25, 74, 45, 95, 64, 54, 204, 138, 60,
        10, 6, 172, 68, 197, 147, 171, 69, 146, 192, 229, 89, 214, 194, 203, 182, 82, 53, 96, 21,
        179, 194, 157, 213, 10,
    ];

    const SERVER_KEY_DER: &[u8] = &[
        48, 129, 182, 2, 1, 0, 48, 16, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 5, 43, 129, 4, 0, 34,
        4, 129, 158, 48, 129, 155, 2, 1, 1, 4, 48, 101, 223, 116, 64, 86, 81, 240, 44, 103, 185,
        233, 58, 220, 179, 144, 100, 64, 143, 130, 223, 122, 209, 135, 156, 20, 147, 126, 210, 9,
        130, 220, 59, 134, 93, 100, 125, 126, 82, 148, 2, 90, 80, 114, 40, 165, 32, 199, 160, 161,
        100, 3, 98, 0, 4, 106, 208, 179, 88, 7, 189, 26, 22, 176, 188, 208, 228, 159, 157, 232,
        253, 99, 139, 152, 94, 246, 235, 255, 117, 200, 97, 167, 136, 104, 221, 61, 157, 228, 49,
        255, 97, 160, 66, 5, 235, 99, 209, 135, 128, 107, 51, 25, 16, 74, 215, 191, 182, 229, 113,
        189, 33, 106, 186, 101, 117, 220, 73, 235, 208, 82, 186, 215, 150, 107, 132, 72, 33, 161,
        186, 135, 168, 127, 216, 39, 11, 71, 251, 95, 17, 63, 190, 117, 168, 52, 186, 21, 225, 82,
        4, 181, 252,
    ];

    fn test_root_store() -> RootCertStore {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(CA_CERT_DER))
            .expect("valid test CA certificate");
        roots
    }

    fn server_config_with_groups(
        kx_groups: Vec<&'static dyn SupportedKxGroup>,
    ) -> Arc<rustls::ServerConfig> {
        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = kx_groups;
        let cert_chain = vec![CertificateDer::from(SERVER_CERT_DER)];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(SERVER_KEY_DER));
        let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(cert_chain, key)
            .unwrap();
        // Prefer the client's group order when evaluating fallback tiers.
        cfg.ignore_client_order = false;
        Arc::new(cfg)
    }

    fn run_handshake_and_roundtrip(server_cfg: Arc<rustls::ServerConfig>) -> NamedGroup {
        let client_cfg = Arc::new(pqc_client_config_with_roots(test_root_store()));
        let mut client =
            rustls::ClientConnection::new(client_cfg, ServerName::try_from("localhost").unwrap())
                .unwrap();
        let mut server = rustls::ServerConnection::new(server_cfg).unwrap();

        let mut buf = Vec::new();
        while client.is_handshaking() || server.is_handshaking() {
            buf.clear();
            if client.wants_write() {
                client.write_tls(&mut buf).unwrap();
                let mut slice = buf.as_slice();
                while !slice.is_empty() {
                    server.read_tls(&mut slice).unwrap();
                    server.process_new_packets().unwrap();
                }
            }
            buf.clear();
            if server.wants_write() {
                server.write_tls(&mut buf).unwrap();
                let mut slice = buf.as_slice();
                while !slice.is_empty() {
                    client.read_tls(&mut slice).unwrap();
                    client.process_new_packets().unwrap();
                }
            }
        }

        assert_eq!(client.protocol_version(), Some(ProtocolVersion::TLSv1_3));

        // Verify encrypted application data flows cleanly in both directions.
        client.writer().write_all(b"ping-pqc").unwrap();
        buf.clear();
        client.write_tls(&mut buf).unwrap();
        server.read_tls(&mut buf.as_slice()).unwrap();
        server.process_new_packets().unwrap();
        let mut received = [0u8; 8];
        server.reader().read_exact(&mut received).unwrap();
        assert_eq!(&received, b"ping-pqc");

        server.writer().write_all(b"pong-pqc").unwrap();
        buf.clear();
        server.write_tls(&mut buf).unwrap();
        client.read_tls(&mut buf.as_slice()).unwrap();
        client.process_new_packets().unwrap();
        client.reader().read_exact(&mut received).unwrap();
        assert_eq!(&received, b"pong-pqc");

        client.negotiated_key_exchange_group().unwrap().name()
    }

    #[test]
    fn provider_offers_mlkem_hybrids_first_then_p384_before_256bit_curves() {
        let provider = pqc_crypto_provider();
        let group_codes: Vec<u16> = provider
            .kx_groups
            .iter()
            .map(|group| u16::from(group.name()))
            .collect();
        assert_eq!(
            group_codes,
            vec![
                SECP384R1_MLKEM1024_CODEPOINT,
                u16::from(NamedGroup::X25519MLKEM768),
                u16::from(NamedGroup::secp384r1),
                u16::from(NamedGroup::X25519),
                u16::from(NamedGroup::secp256r1),
            ]
        );
    }

    #[test]
    fn negotiates_secp384r1_mlkem1024_when_peer_supports_it() {
        let server_cfg = server_config_with_groups(vec![
            kx_group::X25519,
            kx_group::X25519MLKEM768,
            SECP384R1_MLKEM1024,
        ]);
        let negotiated = run_handshake_and_roundtrip(server_cfg);
        assert_eq!(u16::from(negotiated), SECP384R1_MLKEM1024_CODEPOINT);
    }

    #[test]
    fn negotiates_x25519_mlkem768_before_classical_curves_via_hrr() {
        let server_cfg = server_config_with_groups(vec![
            kx_group::X25519,
            kx_group::SECP384R1,
            kx_group::X25519MLKEM768,
        ]);
        let negotiated = run_handshake_and_roundtrip(server_cfg);
        assert_eq!(negotiated, NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn negotiates_secp384r1_before_x25519_against_classical_only_peer() {
        let server_cfg = server_config_with_groups(vec![
            kx_group::X25519,
            kx_group::SECP256R1,
            kx_group::SECP384R1,
        ]);
        let negotiated = run_handshake_and_roundtrip(server_cfg);
        assert_eq!(negotiated, NamedGroup::secp384r1);
    }

    #[test]
    fn rejects_malformed_secp384r1_mlkem1024_key_shares() {
        assert!(matches!(
            SECP384R1_MLKEM1024.start_and_complete(&[0u8; 32]),
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        ));
        let active = SECP384R1_MLKEM1024.start().unwrap();
        assert_eq!(
            active.pub_key().len(),
            SECP384R1_SHARE_LEN + MLKEM1024_ENCAPS_KEY_LEN
        );
        assert!(matches!(
            active.complete(&[0u8; 32]),
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        ));
    }

    #[tokio::test]
    async fn reqwest_https_client_negotiates_secp384r1_mlkem1024_end_to_end() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_cfg = server_config_with_groups(vec![
            kx_group::X25519,
            kx_group::X25519MLKEM768,
            SECP384R1_MLKEM1024,
        ]);

        let server_task = tokio::task::spawn_blocking(move || {
            let (tcp, _) = listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(server_cfg).unwrap();
            let mut tls_stream = rustls::StreamOwned::new(conn, tcp);

            let mut req_buf = Vec::with_capacity(512);
            let mut chunk = [0u8; 256];
            while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = tls_stream.read(&mut chunk).unwrap();
                assert!(n > 0, "unexpected EOF reading HTTPS request");
                req_buf.extend_from_slice(&chunk[..n]);
            }

            let negotiated = tls_stream
                .conn
                .negotiated_key_exchange_group()
                .unwrap()
                .name();
            let body = r#"{"pqc":true}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            tls_stream.write_all(response.as_bytes()).unwrap();
            tls_stream.flush().unwrap();
            tls_stream.conn.send_close_notify();
            let _ = tls_stream.flush();
            negotiated
        });

        let client = reqwest::Client::builder()
            .use_preconfigured_tls(pqc_client_config_with_roots(test_root_store()))
            .resolve(
                "localhost",
                std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            )
            .build()
            .unwrap();

        let resp: serde_json::Value = client
            .get(format!("https://localhost:{port}/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resp["pqc"], true);

        let negotiated = server_task.await.unwrap();
        assert_eq!(u16::from(negotiated), SECP384R1_MLKEM1024_CODEPOINT);
    }

    fn der_to_pem(label: &str, der: &[u8]) -> String {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(der);
        let mut pem = format!("-----BEGIN {label}-----\n");
        for chunk in encoded.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
            pem.push('\n');
        }
        pem.push_str(&format!("-----END {label}-----\n"));
        pem
    }

    fn find_openssl_with_secp384r1_mlkem1024() -> Option<std::path::PathBuf> {
        let mut candidates = Vec::new();
        if let Some(explicit) = std::env::var_os("OPENSSL_BIN") {
            candidates.push(std::path::PathBuf::from(explicit));
        }
        candidates.push(std::path::PathBuf::from("/opt/homebrew/bin/openssl"));
        candidates.push(std::path::PathBuf::from("/usr/local/bin/openssl"));
        candidates.push(std::path::PathBuf::from("openssl"));

        for bin in candidates {
            let Ok(output) = std::process::Command::new(&bin)
                .args(["list", "-tls-groups"])
                .output()
            else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            let groups = String::from_utf8_lossy(&output.stdout);
            if groups
                .split([':', ' ', '\n', '\r', '\t'])
                .any(|g| g == "SecP384r1MLKEM1024")
            {
                return Some(bin);
            }
        }
        None
    }

    /// Independent wire-level RFC 10024 / SP 800-56C rev 2 interoperability test against
    /// OpenSSL 3.5+ (`openssl s_server -tls1_3 -groups SecP384r1MLKEM1024`).
    ///
    /// Verifies that our custom `SecP384r1MlKem1024` (`0x11ed`) `SupportedKxGroup` agrees on
    /// key-share concatenation (`secp384r1 || mlkem1024`) and shared-secret derivation
    /// (`Z' = Z_secp384r1 || Z_mlkem1024`) with an independent TLS 1.3 implementation.
    #[tokio::test]
    async fn interop_with_independent_openssl_s_server_secp384r1_mlkem1024() {
        let Some(openssl_bin) = find_openssl_with_secp384r1_mlkem1024() else {
            eprintln!(
                "skipping OpenSSL SecP384r1MLKEM1024 interop test: no OpenSSL 3.5+ binary with SecP384r1MLKEM1024 found"
            );
            return;
        };

        let tmp_dir = std::env::temp_dir().join(format!("dw-pqc-openssl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let cert_path = tmp_dir.join("server.pem");
        let key_path = tmp_dir.join("server.key");
        std::fs::write(&cert_path, der_to_pem("CERTIFICATE", SERVER_CERT_DER)).unwrap();
        std::fs::write(&key_path, der_to_pem("PRIVATE KEY", SERVER_KEY_DER)).unwrap();

        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };

        let mut child = std::process::Command::new(&openssl_bin)
            .args([
                "s_server",
                "-tls1_3",
                "-groups",
                "SecP384r1MLKEM1024",
                "-cert",
                cert_path.to_str().unwrap(),
                "-key",
                key_path.to_str().unwrap(),
                "-www",
                "-naccept",
                "1",
                "-accept",
                &format!("127.0.0.1:{port}"),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn openssl s_server");

        let client = reqwest::Client::builder()
            .no_proxy()
            .use_preconfigured_tls(pqc_client_config_with_roots(test_root_store()))
            .resolve(
                "localhost",
                std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            )
            .build()
            .unwrap();

        let url = format!("https://localhost:{port}/");
        let mut last_err = None;
        let mut body = None;
        for _ in 0..40 {
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut err_pipe) = child.stderr.take() {
                    let _ = err_pipe.read_to_string(&mut stderr);
                }
                let _ = std::fs::remove_dir_all(&tmp_dir);
                panic!("openssl s_server exited prematurely ({status}): {stderr}");
            }
            match client.get(&url).send().await {
                Ok(resp) => {
                    assert_eq!(resp.status(), reqwest::StatusCode::OK);
                    body = Some(resp.text().await.unwrap());
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&tmp_dir);

        let html = body.unwrap_or_else(|| {
            panic!(
                "failed to complete SecP384r1MLKEM1024 TLS 1.3 handshake against {:?}: {:?}",
                openssl_bin, last_err
            )
        });
        assert!(
            html.contains("TLSv1.3"),
            "expected TLSv1.3 in openssl s_server -www diagnostic page, got:\n{html}"
        );
        assert!(
            html.contains("SecP384r1MLKEM1024"),
            "expected Negotiated TLS1.3 group SecP384r1MLKEM1024 in openssl s_server -www output, got:\n{html}"
        );
    }
}
